use crate::browser_pool::{BrowserContext, BrowserPool};
use crate::cdp_call;
use crate::diagnostics::DiagnosticsLimiter;
use crate::metrics::Metrics;
use anyhow::Result;
use browser_hive_common::{
    effective_timeout, utils, validate_timeout, ChallengeVerdict, DocumentSnapshot, MainDocument,
    MainDocumentProbe, ProxyParams, SessionMode, WaitResult, WaitStrategyRegistry, WorkerConfig,
    MAX_WAIT_TIMEOUT_MS,
};
use std::time::Duration;

/// Hard timeout for get_content operation (seconds)
/// If Chrome hangs during content retrieval, we bail out after this time
const GET_CONTENT_TIMEOUT_SECS: u64 = 20;

/// Hard timeout for navigation operation (seconds)
/// If Chrome hangs during navigation, we bail out after this time
const NAVIGATION_TIMEOUT_SECS: u64 = 20;

/// Safety margin (seconds) added to wait strategy timeout for the outer hard timeout
/// This ensures we catch stuck CDP calls even if internal timeout doesn't fire
const WAIT_STRATEGY_TIMEOUT_MARGIN_SECS: u64 = 10;
use browser_hive_proto::worker::{
    worker_service_server::WorkerService as WorkerServiceTrait, ErrorCode, HealthCheckResponse,
    ScrapePageRequest, ScrapePageResponse, WorkerStatsResponse,
};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;
use tonic::{Request, Response, Status};
use tracing::{debug, error, info, warn, Instrument};

/// RAII guard that removes a CDP event listener from a tab on drop.
///
/// Tabs are reused across requests in reusable session modes, so a listener
/// registered per request must be removed afterwards to avoid unbounded
/// accumulation on the shared tab. Removal only touches the tab's in-memory
/// listener vector (no CDP call), so it is safe even if the tab's CDP session
/// is already gone (e.g. a timeout/cancel closed it).
pub(crate) struct EventListenerGuard {
    remove: Option<Box<dyn FnOnce() + Send>>,
}

impl EventListenerGuard {
    pub(crate) fn new(remove: impl FnOnce() + Send + 'static) -> Self {
        Self {
            remove: Some(Box::new(remove)),
        }
    }
}

impl Drop for EventListenerGuard {
    fn drop(&mut self) {
        if let Some(remove) = self.remove.take() {
            remove();
        }
    }
}

/// Main-frame documents of one request, captured by the response observer from the top-level
/// document `Network.responseReceived` event. See RESPONSE_OBSERVERS.md.
///
/// The latest response wins (the final document after redirects, or the one a passed challenge
/// navigated to), which is what `status_code` / `response_headers` report. `seq` and `loaded` exist
/// for challenge waiting (`challenge.rs`): a new document is told apart from the first one by its
/// number, and is waited on only once its body has arrived, when it has replaced the previous one.
#[derive(Default)]
struct ObservedDocuments {
    latest: Option<MainDocument>,
    /// CDP request id of `latest`, to match its `loadingFinished`/`loadingFailed`.
    request_id: String,
    seq: u64,
    loaded: bool,
    /// Name of the detector that flagged the first challenge among the request's documents, so a
    /// challenge that passed while nobody waited on it (`passed_unwaited`) is still seen.
    flagged_by: Option<String>,
}

/// The challenge wait's read-only view of [`ObservedDocuments`].
struct ObservedDocumentProbe(Arc<std::sync::Mutex<ObservedDocuments>>);

impl MainDocumentProbe for ObservedDocumentProbe {
    fn latest(&self) -> Option<DocumentSnapshot> {
        let docs = self.0.lock().ok()?;
        docs.latest.as_ref().map(|doc| DocumentSnapshot {
            seq: docs.seq,
            loaded: docs.loaded,
            doc: doc.clone(),
        })
    }
}

/// Marks the latest main document loaded once its body finished (or failed) to arrive.
fn mark_document_loaded(docs: &std::sync::Mutex<ObservedDocuments>, request_id: &str) {
    if let Ok(mut docs) = docs.lock() {
        if docs.latest.is_some() && docs.request_id == request_id {
            docs.loaded = true;
        }
    }
}

/// CDP request id of the main document when it is JSON (see `MainDocument::is_json`).
fn json_document_request_id(docs: &std::sync::Mutex<ObservedDocuments>) -> Option<String> {
    let docs = docs.lock().ok()?;
    docs.latest
        .as_ref()
        .is_some_and(MainDocument::is_json)
        .then(|| docs.request_id.clone())
}

/// The raw body of a response, read from the inspector cache (`Network.getResponseBody`).
fn response_body(tab: &headless_chrome::Tab, request_id: String) -> Result<String> {
    let body =
        tab.call_method(headless_chrome::protocol::cdp::Network::GetResponseBody { request_id })?;
    if body.base_64_encoded {
        anyhow::bail!("the body is base64-encoded");
    }
    Ok(body.body)
}

/// How many distinct kinds of proxy failure are kept per request before only the count grows.
const MAX_PROXY_FAILURE_KINDS: usize = 8;

/// Chromium error texts that mean the **proxy path** failed rather than the origin.
///
/// This is deliberately keyed on Chromium's error taxonomy and not on any provider's status
/// code. For HTTPS the browser reaches the origin through a `CONNECT` tunnel, and the proxy's
/// reply to `CONNECT` is consumed by the network stack — an unavailable peer is typically
/// answered with HTTP 502, but that 502 never surfaces as a status code, only as
/// `ERR_TUNNEL_CONNECTION_FAILED`. Detection therefore works the same for every provider.
///
/// Origin-side failures (`ERR_CONNECTION_REFUSED`, `ERR_NAME_NOT_RESOLVED`, plain `ERR_FAILED`)
/// are deliberately absent: they say nothing about the proxy.
fn is_proxy_error(error_text: &str) -> bool {
    const PROXY_ERRORS: [&str; 8] = [
        "ERR_TUNNEL_CONNECTION_FAILED",
        "ERR_PROXY_CONNECTION_FAILED",
        "ERR_PROXY_AUTH_UNSUPPORTED",
        "ERR_PROXY_CERTIFICATE_INVALID",
        "ERR_UNEXPECTED_PROXY_AUTH",
        "ERR_MANDATORY_PROXY_CONFIGURATION_FAILED",
        "ERR_SOCKS_CONNECTION_FAILED",
        "ERR_SOCKS_CONNECTION_HOST_UNREACHABLE",
    ];
    PROXY_ERRORS.iter().any(|e| error_text.contains(e))
}

/// Resource loads that failed with a proxy/tunnel error during one request.
///
/// Collected by the same CDP `Network` listener that captures the main-document response, so it
/// costs no extra domain and works whether or not browser diagnostics are enabled — these
/// failures are rare, always actionable, and otherwise invisible: when they hit sub-resources
/// the document still returns 200 and only the content is wrong.
///
/// URLs are not tracked here on purpose. `Network.loadingFailed` does not carry one, so naming
/// the resource would require keeping a request-id → URL map for every request; browser
/// diagnostics already does that when it is switched on.
#[derive(Default)]
struct ProxyFailures {
    /// "<resource type> <error text>" → how many loads failed that way.
    by_kind: std::collections::BTreeMap<String, usize>,
    /// Total failures, including those past `MAX_PROXY_FAILURE_KINDS`.
    total: usize,
}

impl ProxyFailures {
    fn record(&mut self, kind: String) {
        self.total += 1;
        if self.by_kind.len() < MAX_PROXY_FAILURE_KINDS || self.by_kind.contains_key(&kind) {
            *self.by_kind.entry(kind).or_insert(0) += 1;
        }
    }

    /// One-line summary, e.g. `Script net::ERR_TUNNEL_CONNECTION_FAILED (x4)`.
    fn summary(&self) -> String {
        self.by_kind
            .iter()
            .map(|(kind, count)| {
                if *count > 1 {
                    format!("{} (x{})", kind, count)
                } else {
                    kind.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The error message for a `SELECTOR_NOT_FOUND` whose page shows markers of an incomplete load
/// (see `page_load.rs`), or `None` when it looks fully loaded and the 4042 stands.
fn page_load_incomplete(
    tracker: &std::sync::Mutex<crate::page_load::PageLoadTracker>,
    selector_message: &str,
) -> Option<String> {
    let (listed, total) = tracker.lock().ok()?.verdict();
    if total == 0 {
        return None;
    }
    let more = if total > listed.len() {
        format!(" (+{} more)", total - listed.len())
    } else {
        String::new()
    };
    Some(format!(
        "{} — page load incomplete: {}{}",
        selector_message,
        listed.join("; "),
        more
    ))
}

/// Detect a redirect that landed on a **different registrable domain** (eTLD+1) than the one
/// requested. Returns `Some(final_registrable_domain)` for an off-domain redirect, or `None`
/// when it is the same site (e.g. `www.example.com` → `shop.example.com`) or when either
/// URL/host/eTLD+1 cannot be determined. It errs toward `None`, so an odd-but-valid
/// navigation is never mislabelled as an off-domain redirect.
fn cross_site_redirect_target(requested_url: &str, final_url: &str) -> Option<String> {
    let host_of = |u: &str| -> Option<String> {
        url::Url::parse(u)
            .ok()?
            .host_str()
            .map(str::to_ascii_lowercase)
    };
    let requested_host = host_of(requested_url)?;
    let final_host = host_of(final_url)?;
    let requested_domain = psl::domain_str(&requested_host)?;
    let final_domain = psl::domain_str(&final_host)?;
    (requested_domain != final_domain).then(|| final_domain.to_string())
}

/// Enable the Fetch domain for this request: with auth handling when the proxy needs credentials,
/// otherwise with only the blocked resource types' patterns, so nothing else is paused.
///
/// ⚠️ This is the **only** place `Fetch.enable` may be called. Each call replaces the previous
/// configuration, and Chrome answers `Fetch.authRequired` only for requests matching the current
/// patterns (measured 2026-09-22): a later call with narrower patterns or without
/// `handleAuthRequests` fails every proxied request with `ERR_INVALID_AUTH_CREDENTIALS`. That is why
/// `BlockedResourceTypesMiddleware` installs its interceptor but never enables Fetch itself.
async fn enable_fetch(
    tab: &Arc<headless_chrome::Tab>,
    proxy_auth: bool,
    blocked_types: &[browser_hive_common::BlockedResourceType],
) -> anyhow::Result<()> {
    let tab = tab.clone();
    let patterns: Option<Vec<_>> =
        (!proxy_auth).then(|| blocked_types.iter().map(|t| t.fetch_pattern()).collect());
    cdp_call::bounded("Fetch.enable", move || {
        tab.enable_fetch(patterns.as_deref(), proxy_auth.then_some(true))
            .map(|_| ())
    })
    .await
}

/// Calculate SHA256 hash of content for compact logging
fn content_hash(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let result = hasher.finalize();
    format!("{:x}", result)
}

/// Check proxy exit IP to detect geo-blocking patterns
/// Adds ~1 second overhead per request
#[allow(dead_code)]
fn check_proxy_exit_ip(tab: &std::sync::Arc<headless_chrome::Tab>) {
    debug!("Checking proxy exit IP...");
    let check_result = (|| -> Result<(), anyhow::Error> {
        let result = tab.evaluate(
            r#"
            (async function() {
                try {
                    const response = await fetch('https://api.ipify.org?format=json', {
                        method: 'GET',
                        headers: { 'Accept': 'application/json' }
                    });
                    const data = await response.json();
                    return JSON.stringify({
                        ip: data.ip,
                        success: true
                    });
                } catch (e) {
                    return JSON.stringify({
                        ip: 'unknown',
                        success: false,
                        error: e.toString()
                    });
                }
            })()
            "#,
            true, // await Promise
        )?;

        if let Some(value) = result.value {
            if let Some(json_str) = value.as_str() {
                debug!("Proxy exit IP info: {}", json_str);
            }
        }
        Ok(())
    })();

    if let Err(e) = check_result {
        warn!("Failed to check proxy IP: {}", e);
    }
}

/// RAII guard that automatically decrements active request counter on drop
struct ActiveRequestGuard {
    counter: Arc<AtomicUsize>,
}

impl ActiveRequestGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self { counter }
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// RAII guard that observes the end-to-end request duration into a histogram on
/// drop, so every return path of `scrape_page` (including early returns) is
/// covered uniformly.
struct RequestTimer {
    start: Instant,
    histogram: prometheus::Histogram,
}

impl RequestTimer {
    fn new(histogram: prometheus::Histogram) -> Self {
        Self {
            start: Instant::now(),
            histogram,
        }
    }
}

impl Drop for RequestTimer {
    fn drop(&mut self) {
        self.histogram.observe(self.start.elapsed().as_secs_f64());
    }
}

/// RAII guard that marks a context busy for the duration of a request.
///
/// On drop it also stamps `last_used_at` with the moment the request **ended**. Idle time is
/// measured from that stamp, and the handler sets it when the request *starts* — so without this
/// a request that runs longer than `max_idle_time` would be counted as idle for its whole
/// duration the instant it finished. In `Dedicated`, where the idle timeout removes the context
/// and is deliberately short, that would tear down the session of a client that is still working.
struct ContextBusyGuard {
    is_busy: Arc<std::sync::atomic::AtomicBool>,
    last_used_at: Arc<tokio::sync::Mutex<Instant>>,
}

impl ContextBusyGuard {
    /// Adopt a context the pool already marked busy when it handed it out.
    ///
    /// Every acquisition path claims its context under the pool lock: a new context is
    /// pre-marked busy before it becomes visible (so AlwaysNew leak reclamation can never
    /// collect a context that was handed out but has not started processing yet), and an
    /// existing one is claimed by compare-and-swap during selection (so two Reusable requests
    /// can never both take it). The flag is already set here — this guard only takes over
    /// clearing it on drop.
    fn adopt(context: &Arc<BrowserContext>) -> Self {
        Self {
            is_busy: context.metadata.is_busy.clone(),
            last_used_at: context.metadata.last_used_at.clone(),
        }
    }

    fn new(context: &Arc<BrowserContext>) -> Result<Self, ()> {
        // Try to set busy flag (compare-and-swap from false to true)
        match context.metadata.is_busy.compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            Ok(_) => Ok(Self::adopt(context)),
            Err(_) => Err(()), // Context is already busy
        }
    }
}

impl Drop for ContextBusyGuard {
    fn drop(&mut self) {
        // `try_lock` because Drop is synchronous. The only other holders of this mutex take it
        // briefly and never across an await, and the context is ours until the flag below is
        // cleared, so contention here does not happen in practice; if it ever did, the stamp
        // stays at the request's start time, which is the pre-existing behaviour.
        if let Ok(mut last_used_at) = self.last_used_at.try_lock() {
            *last_used_at = Instant::now();
        }

        // Cleared last, so the lifecycle monitor can never observe this context as idle while
        // its timestamp still says the request started long ago.
        self.is_busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// RAII guard that closes a `reusable` context's tab when the request ends
/// (`ScopeConfig::close_tab_after_request`), so the page it leaves behind — renderer heap,
/// dedicated workers, cross-site iframes — is not kept loaded until the context's next request.
///
/// Declared right after [`ContextBusyGuard`], so it drops **first**: the tab is taken while the
/// context is still busy and no other request can have picked it up. The next request finds the
/// slot without a tab and creates one in the same CDP context (the lazy path in
/// `scrape_page_internal`), so cookies, storage and the proxy carry over. The close is detached:
/// `Tab::close` can wait up to an hour on a wedged tab. RAII rather than a call at the end of the
/// handler, so a request whose future is dropped mid-flight still releases its page.
struct CloseTabGuard {
    context: Arc<BrowserContext>,
}

impl Drop for CloseTabGuard {
    fn drop(&mut self) {
        // `try_lock` because Drop is synchronous. The request has released the tab by now and the
        // context is still ours (busy), so the lock is free in practice; if it ever is not, the
        // tab stays and the next request reuses it, which is the behaviour without this guard.
        let Ok(mut tab) = self.context.tab.try_lock() else {
            return;
        };
        // `None` after a hard timeout or stalled call: the context was removed with its tab.
        if let Some(tab) = tab.take() {
            crate::browser_pool::close_tab_detached(tab, self.context.metadata.id);
        }
    }
}

/// RAII guard that removes an AlwaysNew context from the pool when the request scope ends.
///
/// Destruction must not depend on control flow reaching a cleanup statement. If the gRPC
/// handler future is dropped mid-flight (client disconnect, coordinator deadline, connection
/// reset) or panics, any explicit cleanup at the end of the handler never runs. In AlwaysNew
/// mode that leaks the context into the pool permanently — it is never reused and never
/// reclaimed by the request path, so the slot is lost until the worker restarts.
///
/// Destruction is idempotent, so this composes with the early destroy that releases the slot
/// as soon as content is retrieved.
struct AlwaysNewContextGuard {
    browser_pool: Arc<RwLock<BrowserPool>>,
    context_id: uuid::Uuid,
    ray_id: String,
    scope: String,
}

impl Drop for AlwaysNewContextGuard {
    fn drop(&mut self) {
        // Drop may run in a non-async context, so the removal is spawned. If no runtime is
        // available (worker shutting down) the whole pool is going away anyway.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let browser_pool = self.browser_pool.clone();
        let context_id = self.context_id;
        let ray_id = std::mem::take(&mut self.ray_id);
        let scope = std::mem::take(&mut self.scope);

        // Drop runs in a freshly spawned task, so the request span does not propagate here.
        // Open a span carrying ray_id/scope so destroy_context's logs stay correlated
        // (span_ray_id, span_scope).
        let span = tracing::info_span!("always_new_context_drop", scope = %scope, ray_id = %ray_id);
        handle.spawn(
            async move {
                browser_pool.read().await.destroy_context(&context_id).await;
            }
            .instrument(span),
        );
    }
}

/// Whether a response's error code means "this worker failed", for
/// `browser_hive_worker_requests_failed` and the `success_rate` in `GetStats`.
///
/// 5xxx codes are operational failures of the worker; 4xxx are client-side conditions (invalid
/// URL, selector not found) and are never counted. gRPC-level errors are counted separately at the
/// handler boundary.
///
/// [`ErrorCode::CapacityExhausted`] is the one 5xxx code that is **not** a failure: it says every
/// slot was taken, which is the pool doing exactly what it is configured to do under load.
/// Counting it would make an overloaded scope indistinguishable from a breaking one on the failure
/// metric and would drag `success_rate` down with it — while the refused demand is already counted
/// where it is actionable, as the coordinator's `requests_rejected_total{reason="no_slots"}`.
fn counts_as_failure(error_code: i32) -> bool {
    if error_code == ErrorCode::CapacityExhausted as i32 {
        return false;
    }
    (5000..6000).contains(&error_code)
}

pub struct WorkerService {
    browser_pool: Arc<RwLock<BrowserPool>>,
    config: WorkerConfig,
    active_requests: Arc<AtomicUsize>,
    total_requests: Arc<AtomicUsize>,
    failed_requests: Arc<AtomicUsize>,
    metrics: Metrics,
    wait_strategy_registry: WaitStrategyRegistry,
    cancellation_token: tokio_cancellation_ext::CancellationToken,
    is_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Worker-wide cap on how often diagnostics may be logged (see `diagnostics` module).
    diagnostics_limiter: Arc<DiagnosticsLimiter>,
    /// Bumped every time the browser process dies and the pool is replaced.
    ///
    /// A request holds an `Arc<BrowserContext>` taken from the pool it started with. When the
    /// browser dies mid-request that context belongs to a dead process — its CDP context is gone
    /// and cannot be recreated — so the request must start over against the new pool rather than
    /// carry on with a stale handle. Comparing this counter across the attempt is what detects
    /// that, and it is precise rather than heuristic: whoever replaced the pool, a pool replaced
    /// during the request means *this* request's context is stale too.
    pool_generation: Arc<AtomicU64>,
    /// Resource types the scope's middlewares drop, read once from the config: a blocked load of
    /// one of these types is counted on `requests_blocked_by_type_total`.
    blocked_resource_types: Arc<[browser_hive_common::BlockedResourceType]>,
}

impl WorkerService {
    pub async fn new(
        config: WorkerConfig,
        metrics: Metrics,
        cancellation_token: tokio_cancellation_ext::CancellationToken,
    ) -> Result<Self> {
        info!(
            "Initializing WorkerService for scope: {}",
            config.scope.name
        );

        let browser_pool = BrowserPool::new(config.scope.clone()).await?;

        if config.scope.diagnostics.enabled {
            info!("Browser diagnostics: {:?}", config.scope.diagnostics);
        }
        let diagnostics_limiter = Arc::new(DiagnosticsLimiter::new(
            config.scope.diagnostics.max_per_minute,
        ));

        let blocked_resource_types = config.scope.blocked_resource_types().into();

        Ok(Self {
            browser_pool: Arc::new(RwLock::new(browser_pool)),
            config,
            active_requests: Arc::new(AtomicUsize::new(0)),
            total_requests: Arc::new(AtomicUsize::new(0)),
            failed_requests: Arc::new(AtomicUsize::new(0)),
            metrics,
            wait_strategy_registry: WaitStrategyRegistry::new(),
            cancellation_token,
            is_ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            diagnostics_limiter,
            pool_generation: Arc::new(AtomicU64::new(0)),
            blocked_resource_types,
        })
    }

    /// Get access to the wait strategy registry for registering custom strategies
    pub fn wait_strategy_registry_mut(&mut self) -> &mut WaitStrategyRegistry {
        &mut self.wait_strategy_registry
    }

    pub fn active_requests(&self) -> Arc<AtomicUsize> {
        self.active_requests.clone()
    }

    pub fn is_ready_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.is_ready.clone()
    }

    /// Shared handle to the browser pool (used by the metrics server to
    /// refresh pool gauges on each Prometheus scrape)
    pub fn browser_pool_handle(&self) -> Arc<RwLock<BrowserPool>> {
        self.browser_pool.clone()
    }

    /// Count a response with a 5xxx operational error code as a failed request.
    fn record_failed_if_5xxx(&self, response: &ScrapePageResponse) {
        if counts_as_failure(response.error_code) {
            self.failed_requests.fetch_add(1, Ordering::SeqCst);
            self.metrics
                .requests_failed
                .with_label_values(&[&self.config.scope.name])
                .inc();
        }
    }

    /// Recreate the browser pool when the browser process has died.
    ///
    /// This can happen when:
    /// 1. `idle_browser_timeout` is reached (default: 1 hour) - headless_chrome kills the browser
    ///    process if it receives no CDP commands for this duration
    /// 2. Browser crashes or is killed externally
    ///
    /// When this happens, all existing tabs become unusable and `browser.new_tab()` will fail
    /// with "connection is closed" error. This method:
    /// - Creates a completely new BrowserPool with a fresh Chrome process
    /// - Replaces the old pool (old browser process is automatically cleaned up)
    /// - All existing contexts are lost (clients will need to get new session IDs)
    ///
    /// This is called automatically when we detect a dead browser during request processing.
    async fn recreate_browser_pool(&self) -> anyhow::Result<()> {
        warn!("Recreating browser pool due to dead browser process");

        let new_pool = BrowserPool::new(self.config.scope.clone()).await?;

        let mut pool_guard = self.browser_pool.write().await;
        *pool_guard = new_pool;

        // Bumped under the write lock, so no request can observe the new pool with the old
        // generation and conclude its context is still valid.
        let generation = self.pool_generation.fetch_add(1, Ordering::SeqCst) + 1;
        drop(pool_guard);

        info!("Browser pool successfully recreated (generation {generation})");
        Ok(())
    }

    /// Take a context out of service after a hard timeout.
    ///
    /// A hard timeout means a CDP call on this tab did not come back, and the tab is the only
    /// handle there is to abort it. Closing it inline used to be the abort — but `Tab::close` is a
    /// CDP call too, waiting up to `idle_browser_timeout` (1 hour) for the same unresponsive
    /// target, and on a runtime thread it froze the whole worker for that hour (production
    /// 2026-09-18: no request, lifecycle tick or metrics scrape for 60 minutes).
    ///
    /// So the context is removed instead of repaired: `destroy_context` closes the tab and disposes
    /// the CDP context on the blocking pool, never awaited, and the slot is rebuilt fresh on
    /// demand. Keeping the context would hand the same possibly-wedged renderer to the next
    /// request. The cost is the context's cookies — in `dedicated` the whole session, which is
    /// why the response carries no `context_id`.
    ///
    /// The caller must release `context.tab` first; `release_context` takes the same mutex.
    async fn discard_stuck_context(&self, context: &Arc<BrowserContext>, reason: &str) {
        warn!(
            "Removing context {} from the pool after {}",
            context.metadata.id, reason
        );
        self.browser_pool
            .read()
            .await
            .destroy_context(&context.metadata.id)
            .await;
    }

    /// End the attempt after a CDP call on this context's tab did not answer (see `cdp_call`).
    ///
    /// Same remedy as a hard timeout — the context is removed and the response carries no
    /// `context_id` — but `BROWSER_ERROR` rather than `TIMEOUT_BROWSER`: the page never got as
    /// far as loading, the browser stopped answering a setup call. Like `discard_stuck_context`,
    /// the caller must release `context.tab` and the pool guard first.
    async fn stalled_call_response(
        &self,
        context: &Arc<BrowserContext>,
        error: &anyhow::Error,
        ray_id: &str,
        start_time: Instant,
    ) -> ScrapePageResponse {
        warn!("{:#}", error);
        self.discard_stuck_context(context, "a stalled CDP call")
            .await;
        let execution_time_ms = start_time.elapsed().as_millis() as u64;
        ScrapePageResponse {
            success: false,
            status_code: 0,
            content: String::new(),
            error_message: format!(
                "{:#} - context {} was removed from the pool (after {}ms)",
                error, context.metadata.id, execution_time_ms
            ),
            error_code: ErrorCode::BrowserError as i32,
            response_headers: std::collections::HashMap::new(),
            execution_time_ms,
            context_id: String::new(), // removed from the pool
            ray_id: ray_id.to_string(),
        }
    }

    /// Arm the AlwaysNew cleanup guard for a context, or nothing outside AlwaysNew mode.
    ///
    /// A helper because the retry path has to arm a second one for the replacement context, and
    /// the two must stay identical.
    fn always_new_guard_for(
        &self,
        is_always_new: bool,
        context: &Arc<BrowserContext>,
        ray_id: &str,
    ) -> Option<AlwaysNewContextGuard> {
        is_always_new.then(|| AlwaysNewContextGuard {
            browser_pool: self.browser_pool.clone(),
            context_id: context.metadata.id,
            ray_id: ray_id.to_string(),
            scope: self.config.scope.name.clone(),
        })
    }

    /// End the attempt after the browser process died and the pool was replaced under it.
    ///
    /// The context this request holds came from the old pool, and its CDP BrowserContext died
    /// with the process — it cannot be recreated, only replaced. Creating the tab in the *new*
    /// browser's default context would let the request finish, which is what this code used to
    /// do, at the cost of quietly dropping the context's isolation and, for providers that route
    /// per context, its proxy: the request would leave through the launch proxy while its span
    /// still named the assigned host, and concurrent requests recovering from the same death
    /// would share that one default context with each other.
    ///
    /// So the attempt ends instead. The handler sees the pool generation moved and retries the
    /// whole request against a context from the new pool, which is what
    /// `acquire_context_with_recovery` already does when the browser dies *before* a context is
    /// bound. A client normally never sees this response — it surfaces only if the retry itself
    /// cannot get a context.
    fn browser_restarted_response(
        &self,
        context: &Arc<BrowserContext>,
        ray_id: &str,
        start_time: Instant,
    ) -> ScrapePageResponse {
        warn!(
            "Browser pool was replaced while this request was running - context {} belonged to \
             the dead process, retrying the request with a fresh context",
            context.metadata.id
        );

        let execution_time_ms = start_time.elapsed().as_millis() as u64;
        ScrapePageResponse {
            success: false,
            status_code: 0,
            content: String::new(),
            error_message: format!(
                "Browser process died and the pool was recreated; context {} is stale (after {}ms)",
                context.metadata.id, execution_time_ms
            ),
            error_code: ErrorCode::BrowserError as i32,
            response_headers: std::collections::HashMap::new(),
            execution_time_ms,
            // Deliberately empty even in Dedicated: this context died with the browser process,
            // so its id addresses nothing. (A client normally never sees this response — the
            // handler retries against the new pool and returns that attempt's answer.)
            context_id: String::new(),
            ray_id: ray_id.to_string(),
        }
    }

    /// The `context_id` a response may carry.
    ///
    /// The field is an **address**: it is only worth returning where a later request can use it
    /// to come back to this context, which is `Dedicated` alone. In `AlwaysNew` the context dies
    /// with the request, and in `Reusable` it belongs to no one in particular — returning its id
    /// there would make the coordinator mint a session for a context that any other client may be
    /// handed next. Empty is what stops that.
    fn addressable_context_id(&self, context: &Arc<BrowserContext>) -> String {
        if self.config.scope.session_mode.returns_session_id() {
            context.metadata.id.to_string()
        } else {
            String::new()
        }
    }

    /// The session a request arrived with, echoed back on an answer that never touched it.
    ///
    /// Clients of `dedicated` scopes rely on the contract that a response without a session
    /// means the session is gone (ERROR_HANDLING.md, "Session Management"). A request rejected
    /// before its context is even looked up — an invalid URL — leaves the session intact, so it
    /// must carry the id back, but only if the context still exists: echoing an id the pool no
    /// longer has would keep the client on a dead session. Empty in every other mode.
    async fn surviving_session_context_id(&self, context_id: &str) -> String {
        if context_id.is_empty() || !self.config.scope.session_mode.returns_session_id() {
            return String::new();
        }
        let pool = self.browser_pool.read().await;
        match pool.find_context_by_id(context_id).await {
            Some(context) => context.metadata.id.to_string(),
            None => String::new(),
        }
    }

    /// Check if an error indicates the browser process is dead.
    fn is_dead_browser_error(error_msg: &str) -> bool {
        error_msg.contains("connection is closed") || error_msg.contains("No such process")
    }

    /// Check if an error indicates only the tab's CDP session is dead (but browser is alive).
    /// This happens after hard timeout closes the tab - the CDP session is gone but the
    /// browser process and CDP context (with cookies/storage) are still valid.
    fn is_dead_tab_error(error_msg: &str) -> bool {
        error_msg.contains("No session with given id")
    }

    /// Acquire a context for a request that arrived **without** a session id.
    ///
    /// - `AlwaysNew`: always a new context, destroyed when the request ends.
    /// - `Reusable`: the least-used idle context, or a new one up to `max_contexts`.
    /// - `Dedicated`: always a new context — every context already in the pool belongs to
    ///   somebody, and a session reaches its own through `find_context_by_id` instead.
    ///
    /// # Parameters
    /// * `pool` - The browser pool to acquire context from
    /// * `proxy_params` - Proxy parameters (country_code, etc.) for context creation
    async fn acquire_context(
        &self,
        pool: &BrowserPool,
        proxy_params: &ProxyParams,
        origin: Option<&str>,
    ) -> anyhow::Result<Option<Arc<BrowserContext>>> {
        match self.config.scope.session_mode {
            SessionMode::AlwaysNew => pool.create_always_new_context(proxy_params).await,
            SessionMode::Reusable => pool.get_or_create_context(proxy_params, origin).await,
            SessionMode::Dedicated => pool.create_dedicated_context(proxy_params).await,
        }
    }

    /// The key a block is remembered under: the registrable domain (eTLD+1) of the request URL.
    ///
    /// eTLD+1 rather than the exact host, because a block is decided by the site: an origin that
    /// refuses `www.example.com` refuses `shop.example.com` from the same address, and the CDN
    /// deciding it is usually shared across both. The same unit the off-domain redirect check
    /// uses, for the same reason.
    ///
    /// The request's challenge outcome, on the span (`challenge`, `challenge_detector`, and
    /// `challenge_ms` when the phase dealt with it) and in `page_requests_total` — only in scopes
    /// that recognise challenges, and only for requests whose navigation got a page. `waited` is
    /// the challenge phase's verdict, judged together with the final document and `flagged_by`
    /// (from the response observer) by `classify_challenge`: a `failed` window followed by a page
    /// that is no challenge is `passed_late`; without a verdict, a challenge nobody waited on is
    /// `skipped`, and a page that replaced a challenge seen earlier is `passed_unwaited`.
    fn record_challenge(
        &self,
        url: &str,
        final_document: &MainDocument,
        flagged_by: Option<String>,
        navigated: bool,
        waited: Option<(ChallengeVerdict, Duration)>,
    ) {
        let detectors = &self.config.scope.challenge_detectors;
        if detectors.is_empty() || !navigated {
            return;
        }
        let span = tracing::Span::current();
        let verdict = waited.map(|(verdict, spent)| {
            span.record("challenge_ms", spent.as_millis() as u64);
            verdict
        });
        let (outcome, detector) = browser_hive_common::challenge::classify_challenge(
            detectors,
            verdict,
            final_document,
            flagged_by,
        );
        span.record("challenge", outcome.as_str());
        if let Some(detector) = detector {
            span.record("challenge_detector", detector.as_str());
        }
        let site = crate::third_party::host_of(url)
            .unwrap_or_else(|| crate::third_party::UNKNOWN_SITE.to_string());
        self.metrics
            .third_party
            .page_request(&site, outcome.as_str());
    }

    /// `None` — no quarantine bookkeeping at all — when the scope has the feature off, when the
    /// mode cannot act on it (only `reusable` chooses between contexts), or when the URL has no
    /// registrable domain (an IP literal, a non-HTTP scheme). Erring toward `None` keeps the
    /// mechanism from ever inventing a key it would then never match again.
    fn quarantine_origin(&self, url: &str) -> Option<String> {
        if self.config.scope.block_quarantine.is_zero()
            || self.config.scope.session_mode != SessionMode::Reusable
        {
            return None;
        }
        let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
        psl::domain_str(&host).map(str::to_string)
    }

    /// Why no context could be acquired, in the terms of the mode the client is talking to.
    ///
    /// The three modes exhaust capacity for genuinely different reasons, and the difference is
    /// operationally important: "all session slots claimed" is answered by more workers or a
    /// shorter idle timeout, "all contexts busy" by more concurrency.
    fn capacity_exhausted_message(&self, after_recovery: bool) -> String {
        let suffix = if after_recovery {
            " after pool recreation"
        } else {
            ""
        };
        let max = self.config.scope.max_contexts;
        match self.config.scope.session_mode {
            SessionMode::AlwaysNew => {
                format!("No available slots{suffix} - max contexts limit ({max}) reached")
            }
            SessionMode::Reusable => {
                format!("No available contexts{suffix} - all {max} contexts are busy")
            }
            SessionMode::Dedicated => format!(
                "No available session slots{suffix} - all {max} contexts are claimed by sessions \
                 (a session holds its slot until it goes idle for {:?})",
                self.config.scope.lifecycle.max_idle_time
            ),
        }
    }

    /// Acquire a context with automatic browser pool recovery on dead browser.
    ///
    /// If context creation fails due to dead browser (connection closed), this method
    /// will recreate the browser pool and retry once.
    ///
    /// # Parameters
    /// * `start_time` - Request start time for execution_time_ms calculation
    /// * `ray_id` - Request tracing ID for logging
    /// * `proxy_params` - Proxy parameters (country_code, etc.) for context creation
    async fn acquire_context_with_recovery(
        &self,
        start_time: Instant,
        ray_id: &str,
        proxy_params: &ProxyParams,
        origin: Option<&str>,
    ) -> Result<Arc<BrowserContext>, Response<ScrapePageResponse>> {
        let mode_name = self.config.scope.session_mode.as_str();

        debug!(
            "Acquiring context ({} mode) with country_code={:?}",
            mode_name, proxy_params.country_code
        );

        let browser_pool_guard = self.browser_pool.read().await;

        match self
            .acquire_context(&browser_pool_guard, proxy_params, origin)
            .await
        {
            Ok(Some(ctx)) => Ok(ctx),
            Ok(None) => {
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                Err(Response::new(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: self.capacity_exhausted_message(false),
                    error_code: ErrorCode::CapacityExhausted as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id: String::new(),
                    ray_id: ray_id.to_string(),
                }))
            }
            Err(e) => {
                let error_msg = e.to_string();

                // Check if browser process is dead - attempt recovery
                if Self::is_dead_browser_error(&error_msg) {
                    warn!(
                        "Browser process appears dead during context creation ({} mode) - attempting recovery: {}",
                        mode_name, error_msg
                    );

                    drop(browser_pool_guard); // Release read lock before recreation

                    // Recreate browser pool
                    if let Err(recreate_err) = self.recreate_browser_pool().await {
                        let execution_time_ms = start_time.elapsed().as_millis() as u64;
                        return Err(Response::new(ScrapePageResponse {
                            success: false,
                            status_code: 0,
                            content: String::new(),
                            error_message: format!(
                                "Failed to recreate browser pool for scope '{}': {} (original error: {})",
                                self.config.scope.name, recreate_err, error_msg
                            ),
                            error_code: ErrorCode::BrowserError as i32,
                            response_headers: std::collections::HashMap::new(),
                            execution_time_ms,
                            context_id: String::new(),
                            ray_id: ray_id.to_string(),
                        }));
                    }

                    // Retry with new pool
                    let new_pool_guard = self.browser_pool.read().await;
                    match self
                        .acquire_context(&new_pool_guard, proxy_params, origin)
                        .await
                    {
                        Ok(Some(ctx)) => {
                            debug!("Successfully acquired context after browser pool recovery");
                            Ok(ctx)
                        }
                        Ok(None) => {
                            let execution_time_ms = start_time.elapsed().as_millis() as u64;
                            Err(Response::new(ScrapePageResponse {
                                success: false,
                                status_code: 0,
                                content: String::new(),
                                error_message: self.capacity_exhausted_message(true),
                                error_code: ErrorCode::CapacityExhausted as i32,
                                response_headers: std::collections::HashMap::new(),
                                execution_time_ms,
                                context_id: String::new(),
                                ray_id: ray_id.to_string(),
                            }))
                        }
                        Err(retry_err) => {
                            let execution_time_ms = start_time.elapsed().as_millis() as u64;
                            Err(Response::new(ScrapePageResponse {
                                success: false,
                                status_code: 0,
                                content: String::new(),
                                error_message: format!(
                                    "Failed to create context after pool recreation: {}",
                                    retry_err
                                ),
                                error_code: ErrorCode::ContextCreationFailed as i32,
                                response_headers: std::collections::HashMap::new(),
                                execution_time_ms,
                                context_id: String::new(),
                                ray_id: ray_id.to_string(),
                            }))
                        }
                    }
                } else {
                    // Some other error - not a dead browser
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                    Err(Response::new(ScrapePageResponse {
                        success: false,
                        status_code: 0,
                        content: String::new(),
                        error_message: format!("Failed to create context: {}", e),
                        error_code: ErrorCode::ContextCreationFailed as i32,
                        response_headers: std::collections::HashMap::new(),
                        execution_time_ms,
                        context_id: String::new(),
                        ray_id: ray_id.to_string(),
                    }))
                }
            }
        }
    }

    /// `claimed`: the context came from `acquire_context`, which hands it out already marked
    /// busy, so the guard adopts the flag. `false` only for a session continuation, whose
    /// context is looked up by id and claimed here.
    async fn scrape_page_internal(
        &self,
        req: &ScrapePageRequest,
        context: Arc<BrowserContext>,
        claimed: bool,
        ray_id: &str,
    ) -> Result<ScrapePageResponse, Status> {
        let start_time = Instant::now();

        // Set context as busy (RAII guard will clear on drop). A context from the pool's
        // acquisition methods is already busy - claimed there, under the pool lock, so that two
        // requests can never select the same one - and the guard adopts the flag instead of
        // setting it; the compare-and-swap would fail on a perfectly valid context.
        let busy_guard_result = if claimed {
            Ok(ContextBusyGuard::adopt(&context))
        } else {
            ContextBusyGuard::new(&context)
        };

        // A context that is already busy is never a malfunction and never a capacity problem: it
        // is *this client's own* session still serving its previous request (only `dedicated`
        // addresses a context by id, so only there can a client collide with itself). Hence
        // `SESSION_BUSY` (4xxx) rather than `BROWSER_ERROR`, which blamed the browser, counted
        // the request as a failure and told an operator to look at logs that hold nothing.
        // The coordinator must not retry it on another pod either — the session lives in this
        // context on this pod, and anywhere else is a different session.
        let _busy_guard = match busy_guard_result {
            Ok(guard) => guard,
            Err(_) => {
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                let last_used = context.metadata.last_used_at.lock().await;
                let total_reqs = context.metadata.total_requests.load(Ordering::SeqCst);
                let cache_size = context.metadata.cache_size_mb.load(Ordering::SeqCst);
                return Ok(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: format!(
                        "Context {} is already busy (created: {:?}, last_used: {:?}, total_requests: {}, cache_size_mb: {}) (after {}ms)",
                        context.metadata.id, context.metadata.created_at, *last_used, total_reqs, cache_size, execution_time_ms
                    ),
                    error_code: ErrorCode::SessionBusy as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id: self.addressable_context_id(&context),
                    ray_id: ray_id.to_string(),
                });
            }
        };

        // Declared after `_busy_guard`, so it runs while the context is still busy.
        let _close_tab_guard = (self.config.scope.close_tab_after_request
            && self.config.scope.session_mode == SessionMode::Reusable)
            .then(|| CloseTabGuard {
                context: context.clone(),
            });

        // Extract domain (used in error messages below)
        // NOTE: Invalid URL is not a gRPC error - we return response with error code
        let domain = match utils::extract_domain(&req.url) {
            Ok(d) => d,
            Err(e) => {
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                return Ok(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: format!("Invalid URL: {}", e),
                    error_code: ErrorCode::InvalidUrl as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id: self.addressable_context_id(&context),
                    ray_id: ray_id.to_string(),
                });
            }
        };

        // Update usage metrics
        *context.metadata.last_used_at.lock().await = Instant::now();
        context
            .metadata
            .total_requests
            .fetch_add(1, Ordering::SeqCst);

        // Get or create tab for this context.
        // Tab might be None if:
        // 1. Context was just recycled but Chrome WebSocket connection was dead
        // 2. Browser process was restarted or died due to idle_browser_timeout
        // In such cases, we lazily create a new tab on-demand.
        // Neither is reassigned any more: a request never continues against a pool that was
        // replaced under it, so there is no "re-acquire with the new pool" step.
        let browser_pool_guard = self.browser_pool.read().await;

        // Use context-specific proxy if available, otherwise use global proxy
        let proxy_config = match context.metadata.assigned_proxy_config.as_ref() {
            Some(config) => config.clone(),
            None => {
                // SECURITY: If provider supports per-context proxy, missing assigned_proxy_config is a critical error
                // This means the proxy pool failed to assign an IP, which would leak the worker's real IP
                if browser_pool_guard.supports_per_context_proxy() {
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                    return Ok(ScrapePageResponse {
                        success: false,
                        status_code: 0,
                        content: String::new(),
                        error_message: format!(
                            "SECURITY ERROR: Context {} has no assigned proxy, but provider '{}' requires per-context proxy assignment. \
                            This would expose the worker's real IP address. (after {}ms)",
                            context.metadata.id,
                            browser_pool_guard.get_proxy_provider_name(),
                            execution_time_ms
                        ),
                        error_code: ErrorCode::BrowserError as i32,
                        response_headers: std::collections::HashMap::new(),
                        execution_time_ms,
                        context_id: self.addressable_context_id(&context),
                        ray_id: ray_id.to_string(),
                    });
                }
                // For NoProxy and other non-pooled providers, use global config (safe for local dev)
                browser_pool_guard.get_proxy_config().clone()
            }
        };

        let mut tab_guard = context.tab.lock().await;

        if tab_guard.is_none() {
            debug!(
                "Tab not found in context {} - creating new tab (after recycling, or closed \
                 after the previous request)",
                context.metadata.id
            );

            // An isolated slot whose CDP BrowserContext is gone has nowhere correct to put a tab:
            // cookies, storage and - for providers that route per context - the proxy all live on
            // that context, so a tab in the browser's default context would quietly have none of
            // them and the request would leave through the launch proxy while its span named the
            // assigned host. Drop the slot instead; the next request builds a correct one, whereas
            // keeping it would hand the same broken slot out on every request.
            if context.cdp_context_id.is_none() && browser_pool_guard.uses_isolated_contexts() {
                warn!(
                    "Context {} has no CDP context to create a tab in (its recycling failed) - \
                     removing it from the pool instead of serving the request from the browser's \
                     default context",
                    context.metadata.id
                );
                drop(tab_guard); // destroy_context closes the tab and needs this lock
                browser_pool_guard
                    .destroy_context(&context.metadata.id)
                    .await;

                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                return Ok(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: format!(
                        "Context {} lost its isolated CDP context and was removed from the pool; \
                         retry to get a fresh one (after {}ms)",
                        context.metadata.id, execution_time_ms
                    ),
                    error_code: ErrorCode::BrowserError as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    // The context has just been removed, so its id addresses nothing — even in
                    // Dedicated, where the client must start a new session rather than retry
                    // into a slot that no longer exists.
                    context_id: String::new(),
                    ray_id: ray_id.to_string(),
                });
            }

            // Try to create tab. If it fails, the browser process might be dead.
            //
            // Isolated slots keep their CDP context across a failed recycling, so the tab goes
            // back inside it - same reasoning as the dead-tab recovery further down.
            let created = browser_pool_guard
                .create_tab(context.cdp_context_id.as_deref())
                .await;
            match created {
                Ok(new_tab) => {
                    *tab_guard = Some(new_tab);
                }
                Err(e) if cdp_call::is_stalled(&e) => {
                    drop(tab_guard);
                    drop(browser_pool_guard);
                    return Ok(self
                        .stalled_call_response(&context, &e, ray_id, start_time)
                        .await);
                }
                Err(e) => {
                    let error_msg = e.to_string();

                    // Check if this is a "browser process dead" error
                    if Self::is_dead_browser_error(&error_msg) {
                        warn!(
                            "Browser process appears dead - attempting to recreate browser pool: {}",
                            error_msg
                        );

                        drop(browser_pool_guard); // Release read lock
                        drop(tab_guard); // Release tab lock

                        // Recreate browser pool
                        if let Err(e) = self.recreate_browser_pool().await {
                            let execution_time_ms = start_time.elapsed().as_millis() as u64;
                            return Ok(ScrapePageResponse {
                                success: false,
                                status_code: 0,
                                content: String::new(),
                                error_message: format!(
                                    "Failed to recreate browser pool for scope '{}': {} (after {}ms)",
                                    self.config.scope.name, e, execution_time_ms
                                ),
                                error_code: ErrorCode::BrowserError as i32,
                                response_headers: std::collections::HashMap::new(),
                                execution_time_ms,
                                context_id: self.addressable_context_id(&context),
                                ray_id: ray_id.to_string(),
                            });
                        }

                        // The browser we just replaced took this request's context with it, so
                        // this attempt is over - see `browser_restarted_response`. The handler
                        // retries against the new pool.
                        return Ok(self.browser_restarted_response(&context, ray_id, start_time));
                    } else {
                        // Some other error
                        let execution_time_ms = start_time.elapsed().as_millis() as u64;
                        return Ok(ScrapePageResponse {
                            success: false,
                            status_code: 0,
                            content: String::new(),
                            error_message: format!(
                                "Failed to create tab for context {} (domain: {}): {} (after {}ms)",
                                context.metadata.id, domain, error_msg, execution_time_ms
                            ),
                            error_code: ErrorCode::BrowserError as i32,
                            response_headers: std::collections::HashMap::new(),
                            execution_time_ms,
                            context_id: self.addressable_context_id(&context),
                            ray_id: ray_id.to_string(),
                        });
                    }
                }
            }
        }

        let mut tab = tab_guard.as_ref().unwrap().clone(); // Safe: we ensured tab exists above

        // Enable Fetch before first navigation on this tab: for proxy authentication and/or for
        // the blocked resource types (see `enable_fetch`, the only caller of `Fetch.enable`).
        // NOTE: This can fail if the tab's WebSocket connection has timed out (even though tab exists).
        // In such cases, we recreate the tab and try once more.
        let credentials = proxy_config.get_credentials();
        let proxy_auth = credentials.is_some();
        if proxy_auth || !self.blocked_resource_types.is_empty() {
            let enable_result = enable_fetch(&tab, proxy_auth, &self.blocked_resource_types).await;

            if let Err(e) = enable_result {
                if cdp_call::is_stalled(&e) {
                    drop(tab_guard);
                    drop(browser_pool_guard);
                    return Ok(self
                        .stalled_call_response(&context, &e, ray_id, start_time)
                        .await);
                }
                let error_msg = e.to_string();

                // Check if this is a "dead tab" error (tab's CDP session closed but browser alive).
                // This happens after hard timeout closes the tab to abort stuck CDP calls.
                // We can recover by creating a new tab in the same CDP context (preserving cookies/storage).
                if Self::is_dead_tab_error(&error_msg) {
                    warn!(
                        "Tab CDP session dead ('No session with given id') - recreating tab for context {} (cdp_context_id: {:?})",
                        context.metadata.id,
                        context.cdp_context_id
                    );

                    // Recreate the tab in the slot's own CDP BrowserContext (isolated), which
                    // preserves cookies and storage from previous requests, or in the default
                    // context (shared).
                    let new_tab = match browser_pool_guard
                        .create_tab(context.cdp_context_id.as_deref())
                        .await
                    {
                        Ok(t) => t,
                        Err(e) if cdp_call::is_stalled(&e) => {
                            drop(tab_guard);
                            drop(browser_pool_guard);
                            return Ok(self
                                .stalled_call_response(&context, &e, ray_id, start_time)
                                .await);
                        }
                        Err(e) => {
                            let execution_time_ms = start_time.elapsed().as_millis() as u64;
                            return Ok(ScrapePageResponse {
                                success: false,
                                status_code: 0,
                                content: String::new(),
                                error_message: format!(
                                    "Failed to recreate tab (cdp_context_id: {:?}) for context {}: {} (after {}ms)",
                                    context.cdp_context_id, context.metadata.id, e, execution_time_ms
                                ),
                                error_code: ErrorCode::BrowserError as i32,
                                response_headers: std::collections::HashMap::new(),
                                execution_time_ms,
                                context_id: self.addressable_context_id(&context),
                                ray_id: ray_id.to_string(),
                            });
                        }
                    };

                    tab = new_tab.clone();
                    *tab_guard = Some(new_tab);

                    // Retry enable_fetch on the recreated tab
                    if let Err(e) =
                        enable_fetch(&tab, proxy_auth, &self.blocked_resource_types).await
                    {
                        if cdp_call::is_stalled(&e) {
                            drop(tab_guard);
                            drop(browser_pool_guard);
                            return Ok(self
                                .stalled_call_response(&context, &e, ray_id, start_time)
                                .await);
                        }
                        let execution_time_ms = start_time.elapsed().as_millis() as u64;
                        return Ok(ScrapePageResponse {
                            success: false,
                            status_code: 0,
                            content: String::new(),
                            error_message: format!(
                                "Failed to enable fetch after tab recreation for context {} (domain: {}): {} (after {}ms)",
                                context.metadata.id, domain, e, execution_time_ms
                            ),
                            error_code: ErrorCode::BrowserError as i32,
                            response_headers: std::collections::HashMap::new(),
                            execution_time_ms,
                            context_id: self.addressable_context_id(&context),
                            ray_id: ray_id.to_string(),
                        });
                    }

                    info!(
                        "Successfully recreated tab after dead session for context {} (cdp_context_id: {:?})",
                        context.metadata.id,
                        context.cdp_context_id
                    );
                }
                // Check if this is a "connection closed" error (WebSocket timeout or dead browser)
                else if error_msg.contains("connection is closed") {
                    warn!(
                        "Tab WebSocket connection closed - attempting tab recreation for context {}",
                        context.metadata.id
                    );

                    // Try to create new tab. If this also fails, browser process might be dead.
                    //
                    // Only the tab's socket is suspect here, so an isolated slot's CDP context is
                    // still alive and the tab goes back inside it - same rule as the branch above
                    // and as the lazy creation earlier: a request is never served from the
                    // browser's default context, which would silently cost it its isolation and,
                    // for providers that route per context, its proxy.
                    let recreated = browser_pool_guard
                        .create_tab(context.cdp_context_id.as_deref())
                        .await;
                    match recreated {
                        Ok(new_tab) => {
                            tab = new_tab.clone();
                            *tab_guard = Some(new_tab);

                            // Retry enable_fetch on fresh tab
                            if let Err(e) =
                                enable_fetch(&tab, proxy_auth, &self.blocked_resource_types).await
                            {
                                if cdp_call::is_stalled(&e) {
                                    drop(tab_guard);
                                    drop(browser_pool_guard);
                                    return Ok(self
                                        .stalled_call_response(&context, &e, ray_id, start_time)
                                        .await);
                                }
                                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                                return Ok(ScrapePageResponse {
                                    success: false,
                                    status_code: 0,
                                    content: String::new(),
                                    error_message: format!(
                                        "Failed to enable fetch after tab recreation for context {} (domain: {}): {} (after {}ms)",
                                        context.metadata.id, domain, e, execution_time_ms
                                    ),
                                    error_code: ErrorCode::BrowserError as i32,
                                    response_headers: std::collections::HashMap::new(),
                                    execution_time_ms,
                                    context_id: self.addressable_context_id(&context),
                                    ray_id: ray_id.to_string(),
                                });
                            }
                        }
                        Err(e) if cdp_call::is_stalled(&e) => {
                            drop(tab_guard);
                            drop(browser_pool_guard);
                            return Ok(self
                                .stalled_call_response(&context, &e, ray_id, start_time)
                                .await);
                        }
                        Err(e) => {
                            let tab_error = e.to_string();

                            // Browser process is dead - recreate entire pool
                            if Self::is_dead_browser_error(&tab_error) {
                                warn!("Browser process appears dead during tab recreation - recreating pool");

                                drop(browser_pool_guard);
                                drop(tab_guard);

                                if let Err(e) = self.recreate_browser_pool().await {
                                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                                    return Ok(ScrapePageResponse {
                                        success: false,
                                        status_code: 0,
                                        content: String::new(),
                                        error_message: format!(
                                            "Failed to recreate browser pool for scope '{}' during tab recreation: {} (after {}ms)",
                                            self.config.scope.name, e, execution_time_ms
                                        ),
                                        error_code: ErrorCode::BrowserError as i32,
                                        response_headers: std::collections::HashMap::new(),
                                        execution_time_ms,
                                        context_id: self.addressable_context_id(&context),
                                        ray_id: ray_id.to_string(),
                                    });
                                }

                                // Same as the lazy-creation path above: the replaced browser took
                                // this request's context with it, so the attempt ends here and
                                // the handler retries against the new pool.
                                return Ok(
                                    self.browser_restarted_response(&context, ray_id, start_time)
                                );
                            } else {
                                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                                return Ok(ScrapePageResponse {
                                    success: false,
                                    status_code: 0,
                                    content: String::new(),
                                    error_message: format!(
                                        "Failed to create tab for context {} (domain: {}): {} (after {}ms)",
                                        context.metadata.id, domain, tab_error, execution_time_ms
                                    ),
                                    error_code: ErrorCode::BrowserError as i32,
                                    response_headers: std::collections::HashMap::new(),
                                    execution_time_ms,
                                    context_id: self.addressable_context_id(&context),
                                    ray_id: ray_id.to_string(),
                                });
                            }
                        }
                    }
                } else {
                    // Some other error
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                    return Ok(ScrapePageResponse {
                        success: false,
                        status_code: 0,
                        content: String::new(),
                        error_message: format!(
                            "Failed to enable fetch for context {} (domain: {}): {} (after {}ms)",
                            context.metadata.id, domain, error_msg, execution_time_ms
                        ),
                        error_code: ErrorCode::BrowserError as i32,
                        response_headers: std::collections::HashMap::new(),
                        execution_time_ms,
                        context_id: self.addressable_context_id(&context),
                        ray_id: ray_id.to_string(),
                    });
                }
            }

            // Set proxy credentials
            if let Some((username, password)) = &credentials {
                if let Err(e) = tab.authenticate(Some(username.clone()), Some(password.clone())) {
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                    return Ok(ScrapePageResponse {
                        success: false,
                        status_code: 0,
                        content: String::new(),
                        error_message: format!(
                            "Failed to set auth for context {} (domain: {}): {} (after {}ms)",
                            context.metadata.id, domain, e, execution_time_ms
                        ),
                        error_code: ErrorCode::BrowserError as i32,
                        response_headers: std::collections::HashMap::new(),
                        execution_time_ms,
                        context_id: self.addressable_context_id(&context),
                        ray_id: ray_id.to_string(),
                    });
                }

                debug!("Enabled proxy authentication for tab before navigation");
            }
        }
        drop(browser_pool_guard); // Release read lock

        // Response Observer: main-document HTTP response headers.
        //
        // This is the first (and currently only) "response observer" — a per-request hook
        // that extracts wire-level facts of the top-level navigation that the DOM/JS cannot
        // see (see RESPONSE_OBSERVERS.md for the concept and the planned trait-based
        // generalization to status/exit-IP/redirects/protocol/etc.).
        //
        // Mechanism: enable the CDP Network domain and record the response for the top-level
        // frame (main frame id == target id). The Performance API cannot expose headers, and
        // CDP also carries the authoritative HTTP status, so both are read from this single
        // event. The listener is removed on drop so it does not accumulate on reused tabs.
        // Failure to enable is non-fatal: the request falls back to the Performance-API
        // status and empty headers.
        //
        // The same listener also records proxy/tunnel failures (see `ProxyFailures`): they
        // arrive on the already-enabled domain, and a sub-resource lost to a dead tunnel is
        // otherwise invisible — the document still returns 200.
        //
        // It also counts the loads dropped by the scope's blocked-URL list
        // (`BlockedUrlsMiddleware`), which arrive on the same event with `blockedReason:
        // inspector`. A mistyped pattern blocks nothing and looks exactly like a page that
        // carries no trackers, so without this count there is no way to tell from production
        // whether a list is in force.
        let main_response_holder: Arc<std::sync::Mutex<ObservedDocuments>> =
            Arc::new(std::sync::Mutex::new(ObservedDocuments::default()));
        let proxy_failure_holder: Arc<std::sync::Mutex<ProxyFailures>> =
            Arc::new(std::sync::Mutex::new(ProxyFailures::default()));
        let blocked_url_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Third-party host metrics attribute everything to the host the client requested, even
        // after a redirect, so a site stays joinable with the client's own source list. The
        // context remembers it for the iframe sampler (see `third_party.rs`).
        let requested_site = crate::third_party::host_of(&req.url)
            .unwrap_or_else(|| crate::third_party::UNKNOWN_SITE.to_string());
        if let Ok(mut site) = context.site.lock() {
            *site = Some(requested_site.clone());
        }
        let third_party_loads = Arc::new(std::sync::Mutex::new(
            self.metrics.third_party.request_loads(requested_site),
        ));
        // Evidence that the page never finished loading, read only if the request ends as
        // SELECTOR_NOT_FOUND (see `page_load.rs`).
        let page_load = Arc::new(std::sync::Mutex::new(
            crate::page_load::PageLoadTracker::new(&req.url),
        ));
        let header_capture_guard: Option<EventListenerGuard> = {
            use headless_chrome::protocol::cdp::types::Event;
            use headless_chrome::protocol::cdp::Network;

            let tab_for_enable = tab.clone();
            let enabled = cdp_call::bounded("Network.enable", move || {
                tab_for_enable
                    .call_method(Network::Enable {
                        max_total_buffer_size: None,
                        max_resource_buffer_size: None,
                        max_post_data_size: None,
                        report_direct_socket_traffic: None,
                        enable_durable_messages: None,
                    })
                    .map(|_| ())
            })
            .await;
            match enabled {
                Err(e) if cdp_call::is_stalled(&e) => {
                    drop(tab_guard);
                    return Ok(self
                        .stalled_call_response(&context, &e, ray_id, start_time)
                        .await);
                }
                Err(e) => {
                    debug!(
                        "Failed to enable Network domain for response capture: {}",
                        e
                    );
                    None
                }
                Ok(_) => {
                    let main_frame_id = tab.get_target_id().clone();
                    let holder = main_response_holder.clone();
                    let proxy_holder = proxy_failure_holder.clone();
                    let blocked_counter = blocked_url_counter.clone();
                    let loads = third_party_loads.clone();
                    let blocked_types = self.blocked_resource_types.clone();
                    let page_load = page_load.clone();
                    let detectors = self.config.scope.challenge_detectors.clone();
                    let listener: Arc<
                        dyn headless_chrome::browser::tab::EventListener<Event> + Send + Sync,
                    > = Arc::new(move |event: &Event| {
                        if let Event::NetworkRequestWillBeSent(ev) = event {
                            if let Ok(mut loads) = loads.lock() {
                                loads.will_be_sent(
                                    &ev.params.request_id,
                                    &ev.params.request.url,
                                    matches!(ev.params.Type, Some(Network::ResourceType::Document)),
                                );
                            }
                            if let Ok(mut page_load) = page_load.lock() {
                                page_load.will_be_sent(
                                    &ev.params.request_id,
                                    &ev.params.request.url,
                                    ev.params.Type.as_ref(),
                                    matches!(ev.params.Type, Some(Network::ResourceType::Document))
                                        && ev.params.frame_id.as_deref()
                                            == Some(main_frame_id.as_str()),
                                );
                            }
                        }
                        if let Event::NetworkLoadingFinished(ev) = event {
                            mark_document_loaded(&holder, &ev.params.request_id);
                            if let Ok(mut loads) = loads.lock() {
                                loads.finished(&ev.params.request_id);
                            }
                            if let Ok(mut page_load) = page_load.lock() {
                                page_load.finished(&ev.params.request_id);
                            }
                        }
                        if let Event::NetworkLoadingFailed(ev) = event {
                            mark_document_loaded(&holder, &ev.params.request_id);
                            if is_proxy_error(&ev.params.error_text) {
                                proxy_holder.lock().unwrap().record(format!(
                                    "{:?} {}",
                                    ev.params.Type, ev.params.error_text
                                ));
                            }
                            // `inspector` is the reason CDP reports for a load we dropped
                            // ourselves — by `Network.setBlockedURLs` or by `Fetch.failRequest`
                            // (`BlockedResourceTypesMiddleware`) — never for one the site dropped.
                            let blocked_by_list = matches!(
                                ev.params.blocked_reason,
                                Some(Network::BlockedReason::Inspector)
                            );
                            if blocked_by_list {
                                blocked_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            // Both kinds of block look the same, so a load of a blocked type is
                            // attributed to the type even if the URL list matched it as well.
                            let blocked_type = blocked_by_list
                                .then(|| {
                                    blocked_types
                                        .iter()
                                        .find(|t| t.resource_type == ev.params.Type)
                                })
                                .flatten();
                            if let Ok(mut loads) = loads.lock() {
                                if let Some(t) = blocked_type {
                                    loads.blocked_by_type(t.label);
                                }
                                loads.failed(&ev.params.request_id, blocked_by_list);
                            }
                            if let Ok(mut page_load) = page_load.lock() {
                                page_load.failed(
                                    &ev.params.request_id,
                                    &ev.params.error_text,
                                    ev.params.canceled.unwrap_or(false),
                                    ev.params.blocked_reason.as_ref(),
                                    ev.params.cors_error_status.is_some(),
                                );
                            }
                        }
                        // C6 of `page_load.rs`: the main frame's `load`, not a subframe's.
                        if let Event::PageLifecycleEvent(ev) = event {
                            if ev.params.name == "load" && ev.params.frame_id == main_frame_id {
                                if let Ok(mut page_load) = page_load.lock() {
                                    page_load.load_event();
                                }
                            }
                        }
                        if let Event::NetworkResponseReceived(ev) = event {
                            if let Ok(mut page_load) = page_load.lock() {
                                page_load
                                    .response(&ev.params.request_id, ev.params.response.status);
                            }
                            // Only the top-level document response (main frame == target id).
                            if matches!(ev.params.Type, Network::ResourceType::Document)
                                && ev.params.frame_id.as_deref() == Some(main_frame_id.as_str())
                            {
                                let headers = match &ev.params.response.headers.0 {
                                    Some(serde_json::Value::Object(map)) => map
                                        .iter()
                                        .map(|(k, v)| {
                                            let val = match v {
                                                serde_json::Value::String(s) => s.clone(),
                                                other => other.to_string(),
                                            };
                                            (k.clone(), val)
                                        })
                                        .collect(),
                                    _ => std::collections::HashMap::new(),
                                };
                                // Last matching response wins (final URL after redirects).
                                let document = MainDocument::new(
                                    ev.params.response.status,
                                    headers,
                                    ev.params.response.url.clone(),
                                );
                                let mut docs = holder.lock().unwrap();
                                if docs.flagged_by.is_none() {
                                    docs.flagged_by =
                                        browser_hive_common::challenge::matching_detector(
                                            &detectors, &document,
                                        )
                                        .map(|d| d.name().to_string());
                                }
                                docs.latest = Some(document);
                                docs.request_id = ev.params.request_id.clone();
                                docs.seq += 1;
                                docs.loaded = false;
                            }
                        }
                    });
                    match tab.add_event_listener(listener) {
                        Ok(weak) => {
                            let tab_for_remove = tab.clone();
                            Some(EventListenerGuard::new(move || {
                                let _ = tab_for_remove.remove_event_listener(&weak);
                            }))
                        }
                        Err(e) => {
                            debug!("Failed to add response header listener: {}", e);
                            None
                        }
                    }
                }
            }
        };

        // Start diagnostics capture BEFORE navigating: the failures worth explaining (blocked
        // bundles, JS that throws during load) all happen while the page loads, so a listener
        // registered afterwards sees nothing. Returns None when diagnostics are inactive for
        // this request, in which case no CDP domain is touched.
        //
        // The session emits on drop, which is what covers the early returns below (hard
        // timeouts, cancellation) without a call at every `return`. Its default outcome is
        // "failed"; the success path calls mark_success() further down.
        let mut diagnostics = match crate::diagnostics::start_capture(
            &tab,
            &self.config.scope.diagnostics,
            &self.diagnostics_limiter,
            &req.url,
        )
        .await
        {
            Ok(diagnostics) => diagnostics,
            Err(e) => {
                drop(tab_guard);
                return Ok(self
                    .stalled_call_response(&context, &e, ray_id, start_time)
                    .await);
            }
        };

        // Navigate to URL (reusing existing tab!)
        // NOTE: Navigation errors are NOT critical - we still try to get content (chrome error page)
        // Wrap in spawn_blocking to avoid blocking tokio runtime + support cancellation + hard timeout
        let tab_clone = tab.clone();
        let tab_for_abort = tab.clone(); // Keep reference for forced close on timeout
        let url_clone = req.url.clone();
        let navigate_handle =
            tokio::task::spawn_blocking(move || tab_clone.navigate_to(&url_clone).map(|_| ()));

        let navigation_result = tokio::select! {
            _ = self.cancellation_token.cancelled() => {
                // Terminating - close tab and return immediately
                crate::browser_pool::close_tab_detached(tab_for_abort, context.metadata.id);
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                return Ok(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: "Worker is shutting down, please retry with another instance".to_string(),
                    error_code: ErrorCode::Terminating as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id: self.addressable_context_id(&context),
                    ray_id: ray_id.to_string(),
                });
            }
            _ = tokio::time::sleep(Duration::from_secs(NAVIGATION_TIMEOUT_SECS)) => {
                // Hard timeout on navigation - discard the context, its CDP call cannot be aborted
                warn!(
                    "Navigation hard timeout after {}s - discarding the context",
                    NAVIGATION_TIMEOUT_SECS
                );
                drop(tab_guard); // destroy_context takes this lock
                self.discard_stuck_context(&context, "a hard timeout").await;
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                return Ok(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: format!(
                        "Navigation stuck - hard timeout after {}s (context discarded)",
                        NAVIGATION_TIMEOUT_SECS
                    ),
                    error_code: ErrorCode::TimeoutBrowser as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id: String::new(), // removed from the pool, see discard_stuck_context
                    ray_id: ray_id.to_string(),
                });
            }
            result = navigate_handle => {
                match result {
                    Ok(nav_result) => nav_result,
                    Err(e) => {
                        // Join error - blocking task panicked
                        let execution_time_ms = start_time.elapsed().as_millis() as u64;
                        return Ok(ScrapePageResponse {
                            success: false,
                            status_code: 0,
                            content: String::new(),
                            error_message: format!("Navigation task failed: {}", e),
                            error_code: ErrorCode::BrowserError as i32,
                            response_headers: std::collections::HashMap::new(),
                            execution_time_ms,
                            context_id: self.addressable_context_id(&context),
                            ray_id: ray_id.to_string(),
                        });
                    }
                }
            }
        };

        if let Err(ref e) = navigation_result {
            error!("Navigation failed: {} - will still try to get content", e);
        }

        // Uncomment to check proxy exit IP (adds ~1sec overhead per request)
        // check_proxy_exit_ip(&tab);

        // `WaitOptions` merged over the deprecated flat fields
        let wait = req.resolved_wait();

        // Validate and get effective timeout
        let wait_timeout = if wait.timeout_ms > 0 {
            validate_timeout(wait.timeout_ms).map_err(|e| {
                Status::invalid_argument(format!(
                    "Invalid wait_timeout_ms: {}. Maximum allowed: {} ms",
                    e, MAX_WAIT_TIMEOUT_MS
                ))
            })?
        } else {
            effective_timeout(wait.timeout_ms)
        };

        // Get wait strategy
        let strategy = if wait.strategy.is_empty() {
            self.wait_strategy_registry.default_strategy()
        } else {
            self.wait_strategy_registry
                .get(&wait.strategy)
                .ok_or_else(|| {
                    Status::invalid_argument(format!(
                        "Unknown wait_strategy: '{}'. Available: {:?}",
                        wait.strategy,
                        self.wait_strategy_registry.list_strategies()
                    ))
                })?
        };

        // Prepare selectors for wait strategy (owned strings for spawn_blocking)
        let wait_selector_owned = if !wait.wait_selector.is_empty() {
            Some(wait.wait_selector.clone())
        } else {
            None
        };
        let skip_selector_owned = if !wait.skip_selector.is_empty() {
            Some(wait.skip_selector.clone())
        } else {
            None
        };

        // For logging - use as_str() views
        let wait_selector = wait_selector_owned.as_deref();
        let skip_selector = skip_selector_owned.as_deref();

        // Challenge window: only in a scope that recognises challenges, only when the request
        // asks for one, and never past the wait budget it is spent from. The phase runs when
        // there is a window or a detector that exits on an unresolved challenge, and only with
        // the response observer in place (without it no document is ever seen). Otherwise the
        // strategy starts exactly as it always did.
        let challenge_detectors = self.config.scope.challenge_detectors.clone();
        let challenge_window = if challenge_detectors.is_empty() {
            Duration::ZERO
        } else {
            Duration::from_millis(wait.challenge_timeout_ms.min(wait_timeout) as u64)
        };
        let challenge_phase = header_capture_guard.is_some()
            && browser_hive_common::challenge::challenge_phase_needed(
                &challenge_detectors,
                challenge_window,
            );
        // The challenge phase's verdict and the time the phase took, set by the blocking task.
        let challenge_waited: Arc<std::sync::Mutex<Option<(ChallengeVerdict, Duration)>>> =
            Arc::new(std::sync::Mutex::new(None));

        // Save strategy name before moving strategy into closure
        let strategy_name = strategy.name().to_string();

        // Enrich the request span now that the wait configuration is resolved.
        let span = tracing::Span::current();
        span.record("wait_strategy", strategy_name.as_str());
        span.record("wait_timeout_ms", wait_timeout as u64);

        // Log selector configuration
        info!(
            "Wait strategy config: strategy={},  wait_timeout={}ms, wait_selector={:?}, skip_selector={:?}, challenge_window={:?}",
            strategy_name,
            wait_timeout,
            wait_selector,
            skip_selector,
            challenge_window
        );

        // Wait for page to load using selected strategy with selector checking
        // NOTE: Skip wait strategy if navigation failed (page didn't even start loading)
        // NOTE: Wait strategy errors are NOT critical - we still try to get content
        // Wrap in spawn_blocking + select for cancellation support + hard timeout
        let wait_result = if navigation_result.is_ok() {
            let tab_clone = tab.clone();
            let tab_for_abort = tab.clone(); // Keep reference for forced close on timeout
            let strategy_clone = strategy.clone();
            let cancellation_token = self.cancellation_token.clone();
            let wait_selector_for_closure = wait_selector_owned.clone();
            let skip_selector_for_closure = skip_selector_owned.clone();
            // spawn_blocking runs on a separate thread, so the current tracing span
            // (opened in `scrape_page` and carried via `.instrument(span)`) is NOT active
            // there. Capture it and re-enter inside the closure so all wait-strategy logs
            // (target = browser_hive_common::wait_strategy) inherit the request context
            // (ray_id, url, context_id, wait_strategy, wait_timeout_ms, …) from the span.
            let wait_span = tracing::Span::current();

            let probe = ObservedDocumentProbe(main_response_holder.clone());
            let challenge_cell = challenge_waited.clone();

            let wait_handle = tokio::task::spawn_blocking(move || {
                let _span_guard = wait_span.enter();
                let wait_sel_ref = wait_selector_for_closure.as_deref();
                let skip_sel_ref = skip_selector_for_closure.as_deref();
                // A challenge is dealt with before the strategy runs, so the strategy — selectors
                // included — sees the page that replaced it; the time is taken from its budget.
                let budget = Duration::from_millis(wait_timeout as u64);
                let spent = if challenge_phase {
                    let started = std::time::Instant::now();
                    let verdict = browser_hive_common::challenge::run_challenge_phase(
                        &probe,
                        Some(&tab_clone),
                        &challenge_detectors,
                        challenge_window,
                        budget,
                        &cancellation_token,
                    )?;
                    let spent = started.elapsed();
                    let exit = verdict.as_ref().is_some_and(|v| v.exit);
                    if let (Some(verdict), Ok(mut cell)) = (verdict, challenge_cell.lock()) {
                        *cell = Some((verdict, spent));
                    }
                    // The detector knows waiting is useless: the challenge page is the answer,
                    // as a 403/429 is for the strategy's early exit.
                    if exit {
                        return Ok(WaitResult::Success);
                    }
                    spent
                } else {
                    Duration::ZERO
                };
                // A JSON document has nothing to render and no element to find: once its body has
                // arrived the strategy, selectors included, is skipped.
                let json_budget = budget.saturating_sub(spent);
                if browser_hive_common::challenge::wait_for_json_body(
                    &probe,
                    json_budget,
                    &cancellation_token,
                )? {
                    info!("JSON document - wait strategy and selectors skipped");
                    return Ok(WaitResult::Success);
                }
                strategy_clone.wait_after(
                    spent,
                    &tab_clone,
                    wait_timeout,
                    wait_sel_ref,
                    skip_sel_ref,
                    &cancellation_token,
                )
            });

            // Hard timeout = wait_timeout + safety margin to catch stuck CDP calls
            let hard_timeout_ms = wait_timeout as u64 + (WAIT_STRATEGY_TIMEOUT_MARGIN_SECS * 1000);

            tokio::select! {
                _ = self.cancellation_token.cancelled() => {
                    // Terminating - close tab and return immediately
                    crate::browser_pool::close_tab_detached(tab_for_abort, context.metadata.id);
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                    return Ok(ScrapePageResponse {
                        success: false,
                        status_code: 0,
                        content: String::new(),
                        error_message: "Worker is shutting down, please retry with another instance".to_string(),
                        error_code: ErrorCode::Terminating as i32,
                        response_headers: std::collections::HashMap::new(),
                        execution_time_ms,
                        context_id: self.addressable_context_id(&context),
                        ray_id: ray_id.to_string(),
                    });
                }
                _ = tokio::time::sleep(Duration::from_millis(hard_timeout_ms)) => {
                    // Hard timeout - discard the context, its CDP call cannot be aborted
                    warn!(
                        "Wait strategy hard timeout after {}ms (internal timeout was {}ms) - discarding the context",
                        hard_timeout_ms, wait_timeout
                    );
                    drop(tab_guard); // destroy_context takes this lock
                    self.discard_stuck_context(&context, "a hard timeout").await;
                    if let Some(session) = diagnostics.as_mut() {
                        session.set_error_code(ErrorCode::TimeoutBrowser as i32);
                    }
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                    return Ok(ScrapePageResponse {
                        success: false,
                        status_code: 0,
                        content: String::new(),
                        error_message: format!(
                            "Wait strategy stuck - hard timeout after {}ms (context discarded)",
                            hard_timeout_ms
                        ),
                        error_code: ErrorCode::TimeoutBrowser as i32,
                        response_headers: std::collections::HashMap::new(),
                        execution_time_ms,
                        context_id: String::new(), // removed from the pool, see discard_stuck_context
                        ray_id: ray_id.to_string(),
                    });
                }
                result = wait_handle => {
                    match result {
                        Ok(wait_result) => wait_result,
                        Err(e) => {
                            // Join error - blocking task panicked
                            let execution_time_ms = start_time.elapsed().as_millis() as u64;
                            return Ok(ScrapePageResponse {
                                success: false,
                                status_code: 0,
                                content: String::new(),
                                error_message: format!("Wait strategy task failed: {}", e),
                                error_code: ErrorCode::BrowserError as i32,
                                response_headers: std::collections::HashMap::new(),
                                execution_time_ms,
                                context_id: self.addressable_context_id(&context),
                                ray_id: ray_id.to_string(),
                            });
                        }
                    }
                }
            }
        } else {
            // Navigation failed - skip wait strategy, will return NetworkError
            Ok(WaitResult::Success) // Dummy value, will be overridden by navigation_result check
        };

        // Try to get content even if wait strategy failed
        // NOTE: If we can't get content, return response with empty content and BROWSER_ERROR
        // Wrap in spawn_blocking + select for cancellation support + hard timeout
        //
        // A JSON main document is returned as its raw body: the browser shows it as a `<pre>`
        // wrapper whose `outerHTML` escapes `<` and `&`. The body can be gone from the inspector
        // cache (measured: 11 MB read, 22 MB evicted), in which case `outerHTML` is returned.
        let json_request_id = if navigation_result.is_ok() {
            json_document_request_id(&main_response_holder)
        } else {
            None
        };
        let tab_clone = tab.clone();
        let tab_for_abort = tab.clone(); // Keep reference for forced close on timeout
        let content_span = tracing::Span::current();
        let get_content_handle = tokio::task::spawn_blocking(move || {
            let _span_guard = content_span.enter();
            if let Some(request_id) = json_request_id {
                match response_body(&tab_clone, request_id) {
                    Ok(body) => return Ok(body),
                    Err(e) => warn!("JSON body unavailable, returning outerHTML: {:#}", e),
                }
            }
            tab_clone.get_content()
        });

        let content = tokio::select! {
            _ = self.cancellation_token.cancelled() => {
                // Terminating - close tab and return immediately
                crate::browser_pool::close_tab_detached(tab_for_abort, context.metadata.id);
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                return Ok(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: "Worker is shutting down, please retry with another instance".to_string(),
                    error_code: ErrorCode::Terminating as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id: self.addressable_context_id(&context),
                    ray_id: ray_id.to_string(),
                });
            }
            _ = tokio::time::sleep(Duration::from_secs(GET_CONTENT_TIMEOUT_SECS)) => {
                // Hard timeout on get_content - discard the context, its CDP call cannot be aborted
                warn!(
                    "get_content hard timeout after {}s - discarding the context",
                    GET_CONTENT_TIMEOUT_SECS
                );
                drop(tab_guard); // destroy_context takes this lock
                self.discard_stuck_context(&context, "a hard timeout").await;
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                return Ok(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: format!(
                        "get_content stuck - hard timeout after {}s (context discarded)",
                        GET_CONTENT_TIMEOUT_SECS
                    ),
                    error_code: ErrorCode::BrowserError as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id: String::new(), // removed from the pool, see discard_stuck_context
                    ray_id: ray_id.to_string(),
                });
            }
            result = get_content_handle => {
                match result {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        let execution_time_ms = start_time.elapsed().as_millis() as u64;
                        return Ok(ScrapePageResponse {
                            success: false,
                            status_code: 0,
                            content: String::new(),
                            error_message: format!("Failed to get content: {}", e),
                            error_code: ErrorCode::BrowserError as i32,
                            response_headers: std::collections::HashMap::new(),
                            execution_time_ms,
                            context_id: self.addressable_context_id(&context),
                            ray_id: ray_id.to_string(),
                        });
                    }
                    Err(e) => {
                        let execution_time_ms = start_time.elapsed().as_millis() as u64;
                        return Ok(ScrapePageResponse {
                            success: false,
                            status_code: 0,
                            content: String::new(),
                            error_message: format!("Get content join error: {}", e),
                            error_code: ErrorCode::BrowserError as i32,
                            response_headers: std::collections::HashMap::new(),
                            execution_time_ms,
                            context_id: self.addressable_context_id(&context),
                            ray_id: ray_id.to_string(),
                        });
                    }
                }
            }
        };

        // Page-state and headless-marker snapshots, while the tab is still alive: in AlwaysNew mode the early destroy
        // below tears down the CDP context, after which evaluating anything on the tab fails.
        // Bounded by PAGE_STATE_BUDGET, independent of how much of the wait timeout was spent —
        // a leftover-based budget would be zero exactly on the timeouts worth diagnosing.
        // Skipped when this outcome cannot be logged (see WORKER_DIAGNOSTICS_ERROR_CODES), so
        // diagnostics left on for every domain cost a normal request no extra round-trip.
        let provisional_error_code = match &wait_result {
            Ok(WaitResult::Success) => None,
            Ok(WaitResult::SkipSelectorFound) => Some(ErrorCode::SkipSelectorFound as i32),
            Ok(WaitResult::WaitSelectorNotFound) => Some(ErrorCode::SelectorNotFound as i32),
            Err(_) => Some(ErrorCode::TimeoutBrowser as i32),
        };
        let wants_snapshots = navigation_result.is_ok()
            && diagnostics
                .as_ref()
                .is_some_and(|session| session.wants_snapshots(provisional_error_code));
        if wants_snapshots {
            let snapshots = crate::diagnostics::capture_snapshots(&tab).await;
            if let Some(session) = diagnostics.as_ref() {
                session.set_snapshots(snapshots);
            }
        }

        // Release the tab lock before any path that can destroy this context.
        // `destroy_context` -> `release_context` takes the very same `context.tab` mutex to hand
        // the tab to the detached closer, so holding it across a destroy makes this task await
        // itself: the request never returns and the slot is only freed when the client's deadline
        // drops the future. Two such paths exist below (the AlwaysNew early destroy and the
        // blocked-session release), and nothing after this point needs the guard — `tab` is an
        // `Arc<Tab>` clone taken above and stays valid for the status/URL reads.
        drop(tab_guard);

        // EARLY DESTROY: In AlwaysNew mode, destroy context immediately after getting content
        // This frees the slot for the next request BEFORE we spend time on diagnostics/logging
        // Critical for high-throughput scenarios where max_contexts=1
        if self.config.scope.session_mode == SessionMode::AlwaysNew {
            let browser_pool = self.browser_pool.read().await;
            browser_pool.destroy_context(&context.metadata.id).await;
            info!(
                "Early context destroy completed (AlwaysNew mode): {}",
                context.metadata.id
            );
        }

        // DO NOT close tab - keep it for session reuse!

        // Drain the captured main-document response (status + headers + final URL).
        let (final_document, flagged_by) = {
            let mut docs = main_response_holder.lock().unwrap();
            (
                docs.latest.take().unwrap_or_default(),
                docs.flagged_by.take(),
            )
        };
        self.record_challenge(
            &req.url,
            &final_document,
            flagged_by,
            navigation_result.is_ok(),
            challenge_waited.lock().ok().and_then(|w| w.clone()),
        );
        let MainDocument {
            status: observed_status,
            headers: response_headers,
            url: observed_url,
            ..
        } = final_document;

        // HTTP status code: prefer the authoritative value from the CDP response observer.
        // Fall back to the Performance API only when the observer captured nothing — the
        // Network domain could not be enabled, or the navigation produced no response such
        // as a chrome-error:// page. Returns 0 if it still cannot be determined.
        //
        // A stall here comes after the content was read, so the response stands; only the
        // context goes, since its tab stopped answering.
        let mut context_discarded = false;
        let status_code = if observed_status > 0 {
            observed_status
        } else {
            let tab_for_status = tab.clone();
            let status = cdp_call::bounded("Runtime.evaluate (status fallback)", move || {
                let result = tab_for_status.evaluate(
                    r#"
                    (() => {
                        try {
                            // Performance API - most reliable for navigation
                            const nav = performance.getEntriesByType('navigation')[0];
                            if (nav && nav.responseStatus) {
                                return nav.responseStatus;
                            }

                            // Check for chrome error pages
                            const url = document.URL;
                            if (url.includes('chrome-error://')) {
                                return 0; // Connection error
                            }

                            // Unknown status
                            return 0;
                        } catch (e) {
                            return 0;
                        }
                    })()
                    "#,
                    false,
                )?;
                Ok(result.value.and_then(|v| v.as_u64()).unwrap_or(0) as u32)
            })
            .await;
            match status {
                Ok(status) => status,
                Err(e) => {
                    if cdp_call::is_stalled(&e) {
                        warn!("{:#} - status code unknown", e);
                        self.discard_stuck_context(&context, "a stalled CDP call")
                            .await;
                        context_discarded = true;
                    }
                    0
                }
            }
        };

        let execution_time_ms = start_time.elapsed().as_millis() as u64;

        // Off-domain redirect detection. The final landing URL comes from the response
        // observer (authoritative network-layer URL); fall back to the committed tab URL if
        // the observer captured nothing. Only meaningful when navigation succeeded.
        let final_url = if observed_url.is_empty() {
            tab.get_url()
        } else {
            observed_url
        };
        let redirect_target = if navigation_result.is_ok() {
            cross_site_redirect_target(&req.url, &final_url)
        } else {
            None
        };
        if let Some(target_domain) = &redirect_target {
            debug!(
                "Off-domain redirect detected: {} -> {} (registrable domain '{}')",
                req.url, final_url, target_domain
            );
        }

        // Resource loads lost to the proxy path, recorded by the response observer. Always
        // logged when present, whatever the request's outcome and independent of the browser
        // diagnostics switch: they are rare, actionable, and invisible in the returned content.
        let (proxy_failure_count, proxy_failure_summary) = {
            let failures = proxy_failure_holder.lock().unwrap();
            (failures.total, failures.summary())
        };
        if proxy_failure_count > 0 {
            warn!(
                "{} resource load(s) failed with a proxy/tunnel error: {}",
                proxy_failure_count, proxy_failure_summary
            );
        }

        // Loads dropped by the scope's blocked-URL list. Recorded on the span rather than logged:
        // it is bookkeeping whose only use is confirming the list took effect, and it must not
        // add a line to every request. Omitted when nothing was blocked, so the field's presence
        // is itself the signal.
        let blocked_url_count = blocked_url_counter.load(std::sync::atomic::Ordering::Relaxed);
        if blocked_url_count > 0 {
            tracing::Span::current().record("blocked_requests", blocked_url_count);
        }

        // Build response based on navigation result and wait result.
        // Priority: navigation error > off-domain redirect > wait result.
        let (success, error_message, error_code) = if let Err(e) = navigation_result {
            // Navigation failed. Separate a dead proxy path from a site-side network error:
            // the former is retryable by the client and says nothing about the target site.
            let text = e.to_string();
            if is_proxy_error(&text) {
                (
                    false,
                    format!("Proxy/tunnel failure while navigating: {}", text),
                    ErrorCode::ProxyError,
                )
            } else {
                (
                    false,
                    format!("Failed to navigate to URL: {}", text),
                    ErrorCode::NetworkError,
                )
            }
        } else if redirect_target.is_some() {
            // Redirected to another domain. wait_selector/skip_selector were evaluated
            // against a foreign page, so their outcome is meaningless — discard it and report
            // the redirect instead. This deliberately suppresses any "wait selector not found"
            // / "skip selector found" message.
            (
                false,
                format!(
                    "Redirected to another domain: {} (from {})",
                    final_url, req.url
                ),
                ErrorCode::RedirectToAnotherDomain,
            )
        } else {
            // Navigation succeeded - check wait result
            match wait_result {
                Ok(WaitResult::Success) => (true, String::new(), ErrorCode::None),
                Ok(WaitResult::SkipSelectorFound) => (
                    false,
                    format!("Skip selector '{}' was found", wait.skip_selector),
                    ErrorCode::SkipSelectorFound,
                ),
                Ok(WaitResult::WaitSelectorNotFound) => (
                    false,
                    format!(
                        "Wait selector '{}' was not found within timeout",
                        wait.wait_selector
                    ),
                    ErrorCode::SelectorNotFound,
                ),
                Err(e) => (
                    false,
                    format!("Wait strategy '{}' failed: {}", strategy_name, e),
                    ErrorCode::TimeoutBrowser,
                ),
            }
        };

        // A page whose scripts were lost to a dead tunnel renders as an unfilled template, so
        // it fails as a plain "selector not found" that blames the site. Report the cause
        // instead — but only when the request already failed for a reason those missing
        // resources can explain:
        //   - a successful request stays successful: the client got what it asked for, and the
        //     failures are only in the log;
        //   - a found skip_selector stays as it is: that element really was present, which a
        //     network failure cannot invalidate;
        //   - an off-domain redirect stays as it is: it is a definitive observation.
        // Hard-timeout and cancellation paths return earlier and are not covered here.
        let (error_message, error_code) = if proxy_failure_count > 0
            && matches!(
                error_code,
                ErrorCode::SelectorNotFound | ErrorCode::TimeoutBrowser
            ) {
            (
                format!(
                    "{} — {} resource load(s) failed with a proxy/tunnel error: {}",
                    error_message, proxy_failure_count, proxy_failure_summary
                ),
                ErrorCode::ProxyError,
            )
        } else {
            (error_message, error_code)
        };

        // A selector missing from a page that never finished loading says nothing about the site:
        // a retry through another context usually renders it. Only SELECTOR_NOT_FOUND is
        // reconsidered, and only here — every other outcome drops the tracker unread. Runs after
        // the proxy check, so PROXY_ERROR (the more specific cause) wins.
        let (error_message, error_code) = if error_code == ErrorCode::SelectorNotFound {
            match page_load_incomplete(&page_load, &error_message) {
                Some(message) => (message, ErrorCode::PageLoadIncomplete),
                None => (error_message, error_code),
            }
        } else {
            (error_message, error_code)
        };

        // Tell the diagnostics session how this request ended, so `on_error` mode can decide
        // whether to log. A found skip_selector counts as success: the client asked for that
        // check, so it is an expected outcome rather than a malfunction to explain.
        if let Some(session) = diagnostics.as_mut() {
            session.set_error_code(error_code as i32);
            if success || error_code == ErrorCode::SkipSelectorFound {
                session.mark_success();
            }
        }

        // A `reusable` context the origin has just refused must not be the one handed to the next
        // request for that same origin: with one exit IP pinned per context that request is
        // certain to be refused too, and nothing else would rotate the context for hours. The
        // context is *not* destroyed — it is still warm for every other site it serves, and
        // destroying it would churn the provider's address pool if the block is not about the IP.
        if let Some(origin) = self.quarantine_origin(&req.url) {
            if browser_hive_common::should_exit_early(status_code) {
                let cooldown = self.config.scope.block_quarantine;
                context.metadata.quarantine_origin(&origin, cooldown);
                info!(
                    "Context {} quarantined for {} after HTTP {} ({:?}); it keeps serving other origins",
                    context.metadata.id, origin, status_code, cooldown
                );
            }
        }

        // A blocked session is a finished session: release its slot now instead of holding it —
        // along with the exit IP the origin has just refused — until the idle timeout. The client
        // drops its session on these statuses anyway, so nothing is taken away that was still in
        // use; without this the slot would simply sit there.
        //
        // The context age is logged on purpose. For a gateway provider the useful session length
        // is bounded by the provider's sticky TTL, which providers do not publish: when the TTL
        // expires the exit IP changes under the session and the origin answers the mismatched
        // cookies with a block. If these ages cluster, the cluster *is* the sticky TTL, and
        // `max_lifetime` can then be set just below it — measured rather than guessed.
        let session_destroyed = if self.config.scope.destroy_session_on_block
            && self.config.scope.session_mode == SessionMode::Dedicated
            && browser_hive_common::should_exit_early(status_code)
        {
            info!(
                "Releasing dedicated context {} after HTTP {} (age: {:?}, requests: {})",
                context.metadata.id,
                status_code,
                context.metadata.created_at.elapsed(),
                context.metadata.total_requests.load(Ordering::SeqCst)
            );
            self.browser_pool
                .read()
                .await
                .destroy_context(&context.metadata.id)
                .await;
            true
        } else {
            false
        };

        // A context released as blocked is gone, so its id addresses nothing — the extra
        // condition on top of the usual per-mode rule.
        let context_id = if session_destroyed || context_discarded {
            String::new()
        } else {
            self.addressable_context_id(&context)
        };

        Ok(ScrapePageResponse {
            success,
            status_code,
            content,
            error_message,
            error_code: error_code as i32,
            response_headers,
            execution_time_ms,
            context_id,
            ray_id: ray_id.to_string(),
        })
    }
}

#[tonic::async_trait]
impl WorkerServiceTrait for WorkerService {
    async fn scrape_page(
        &self,
        request: Request<ScrapePageRequest>,
    ) -> Result<Response<ScrapePageResponse>, Status> {
        let req = request.into_inner();

        // Per-request span: every log line emitted while handling this request inherits
        // this context, so in JSON logs it lands under the `span` object (Loki: span_ray_id,
        // span_url, …) while the message stays clean. Optional fields start Empty and are
        // either recorded below (when present in the request) or later once known
        // (context_id, wait_strategy, wait_timeout_ms); Empty fields are omitted from output.
        let span = tracing::info_span!(
            "scrape_page",
            scope = %self.config.scope.name,
            ray_id = %req.ray_id,
            url = %req.url,
            wait_selector = tracing::field::Empty,
            skip_selector = tracing::field::Empty,
            country_code = tracing::field::Empty,
            wait_strategy = tracing::field::Empty,
            wait_timeout_ms = tracing::field::Empty,
            context_id = tracing::field::Empty,
            proxy_host = tracing::field::Empty,
            blocked_requests = tracing::field::Empty,
            challenge_timeout_ms = tracing::field::Empty,
            challenge = tracing::field::Empty,
            challenge_detector = tracing::field::Empty,
            challenge_ms = tracing::field::Empty,
        );
        let wait = req.resolved_wait();
        if !wait.wait_selector.is_empty() {
            span.record("wait_selector", wait.wait_selector.as_str());
        }
        if !wait.skip_selector.is_empty() {
            span.record("skip_selector", wait.skip_selector.as_str());
        }
        if !req.country_code.is_empty() {
            span.record("country_code", req.country_code.as_str());
        }
        // As the client sent it; the window actually used is in the "Wait strategy config" line.
        if wait.challenge_timeout_ms > 0 {
            span.record("challenge_timeout_ms", wait.challenge_timeout_ms);
        }

        async move {
        // Get ray_id from request (coordinator generates it if not provided by client)
        let ray_id = req.ray_id.clone();

        // Track active request (automatically decrements on drop)
        let _active_guard = ActiveRequestGuard::new(self.active_requests.clone());

        // Observe end-to-end request duration on every return path (drop).
        let _duration_timer = RequestTimer::new(
            self.metrics
                .request_duration_seconds
                .with_label_values(&[&self.config.scope.name]),
        );

        let start_time = Instant::now();

        // A worker that has received SIGTERM takes no new work, even while it is still draining
        // the requests it already has (`is_ready` drops at the signal, the token is cancelled
        // only when the drain ends — see `shutdown.rs`). Nothing has been done yet, so the
        // coordinator can re-send this request to another pod at no cost.
        if self.cancellation_token.is_cancelled()
            || !self.is_ready.load(std::sync::atomic::Ordering::SeqCst)
        {
            let execution_time_ms = start_time.elapsed().as_millis() as u64;
            return Ok(Response::new(ScrapePageResponse {
                success: false,
                status_code: 0,
                content: String::new(),
                error_message: "Worker is shutting down, please retry with another instance"
                    .to_string(),
                error_code: ErrorCode::Terminating as i32,
                response_headers: std::collections::HashMap::new(),
                execution_time_ms,
                context_id: String::new(),
                ray_id: ray_id.clone(),
            }));
        }

        info!("Received scraping request for URL: {}", req.url);

        self.total_requests.fetch_add(1, Ordering::SeqCst);
        self.metrics
            .requests_total
            .with_label_values(&[&self.config.scope.name])
            .inc();

        // Validate URL by extracting domain
        // NOTE: Invalid URL is not a gRPC error - we return response with error code
        let _domain = match utils::extract_domain(&req.url) {
            Ok(d) => d,
            Err(e) => {
                let context_id = self.surviving_session_context_id(&req.context_id).await;
                let execution_time_ms = start_time.elapsed().as_millis() as u64;
                return Ok(Response::new(ScrapePageResponse {
                    success: false,
                    status_code: 0,
                    content: String::new(),
                    error_message: format!("Invalid URL: {}", e),
                    error_code: ErrorCode::InvalidUrl as i32,
                    response_headers: std::collections::HashMap::new(),
                    execution_time_ms,
                    context_id,
                    ray_id: ray_id.clone(),
                }));
            }
        };

        // Build proxy params from request (country_code, etc.)
        let proxy_params = if req.country_code.is_empty() {
            ProxyParams::default()
        } else {
            ProxyParams::with_country(&req.country_code)
        };

        // Select context: either by session id (Dedicated only) or acquire a new one.
        //
        // Only `Dedicated` hands out session ids, so only `Dedicated` honours one coming back.
        // An incoming context_id is ignored in the other two modes rather than followed: in
        // `AlwaysNew` the context named by it was destroyed with its request, and in `Reusable`
        // it would address a context that belongs to nobody in particular — which is exactly the
        // shared-session confusion that removing session ids from that mode got rid of.
        let browser_pool_guard = self.browser_pool.read().await;
        let is_always_new = self.config.scope.session_mode == SessionMode::AlwaysNew;

        // The site this request is for, as far as blocked-context bookkeeping is concerned.
        // `None` in every mode but `reusable` and whenever the feature is off, which is what
        // keeps the whole mechanism inert for scopes that did not ask for it.
        let quarantine_origin = self.quarantine_origin(&req.url);
        let should_use_existing_context =
            !req.context_id.is_empty() && self.config.scope.session_mode.returns_session_id();

        let context = if should_use_existing_context {
            // Session continuation: the context keeps its own assigned proxy, so a country_code
            // in this request is ignored — the session's exit identity is already fixed.
            // A context that is busy here means the client sent two concurrent requests on one
            // session (or retried while the first one is still running); that is answered further
            // down with `SESSION_BUSY`, which in this mode is an honest statement about the
            // client's own traffic.
            info!("Looking for existing context: {}", req.context_id);
            let found = match browser_pool_guard.find_context_by_id(&req.context_id).await {
                // A session whose context has used up max_lifetime/max_requests ends here rather
                // than at the monitor's next idle tick, which a busy session never reaches.
                Some(ctx) if browser_pool_guard.end_session_if_used_up(&ctx).await => None,
                found => found,
            };
            match found {
                Some(ctx) => ctx,
                None => {
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;
                    return Ok(Response::new(ScrapePageResponse {
                        success: false,
                        status_code: 0,
                        content: String::new(),
                        error_message: format!("Context not found or expired: {}", req.context_id),
                        error_code: ErrorCode::SessionNotFound as i32,
                        response_headers: std::collections::HashMap::new(),
                        execution_time_ms,
                        context_id: String::new(),
                        ray_id: ray_id.clone(),
                    }));
                }
            }
        } else {
            // No session or AlwaysNew mode - acquire context with automatic recovery
            drop(browser_pool_guard); // Release read lock before context acquisition

            match self
                .acquire_context_with_recovery(start_time, &ray_id, &proxy_params, quarantine_origin.as_deref())
                .await
            {
                Ok(ctx) => ctx,
                Err(response) => {
                    self.record_failed_if_5xxx(response.get_ref());
                    return Ok(response);
                }
            }
        };

        // Now that a context is bound to the request, add it to the request span so every
        // subsequent log line carries it.
        tracing::Span::current().record("context_id", context.metadata.id.to_string().as_str());

        // The exit the response came through. Without it, correlating a block or a rate limit
        // with an address means reproducing the request by hand — which is how the pool's
        // effective host went unnoticed for months. Credentials are never part of this value.
        if let Some(proxy_host) = context.proxy_host.as_deref() {
            tracing::Span::current().record("proxy_host", proxy_host);
        }

        // Guaranteed cleanup (AlwaysNew mode): tie the context's removal to this scope's
        // lifetime rather than to control flow, so it also runs when the handler future is
        // dropped mid-request or panics. Idempotent with the early destroy below.
        let mut always_new_guard = self.always_new_guard_for(is_always_new, &context, &ray_id);

        // Read *after* the context is bound, so only a pool replacement that happens during the
        // attempt below counts - `acquire_context_with_recovery` may legitimately have replaced
        // the pool while getting us this context, and that one is already recovered from.
        let generation_at_start = self.pool_generation.load(Ordering::SeqCst);

        // Execute scraping
        // NOTE: In AlwaysNew mode, context is destroyed inside scrape_page_internal
        // immediately after getting content (before diagnostics) for faster slot release
        let mut result = self
            .scrape_page_internal(&req, context, !should_use_existing_context, &ray_id)
            .await;

        // The browser process died mid-request and the pool was replaced, so the context that
        // attempt held belonged to a dead process: retry the whole thing once against the new
        // pool. The two conditions together are precise, not a heuristic - whoever replaced the
        // pool, it is the same browser process every context in it lived in, so a replacement
        // plus a failure means this request's own browser died and nothing was scraped. A
        // *successful* response is never retried, so no page is ever loaded twice.
        //
        // Exactly once: a second death during the retry is a browser that cannot stay alive, and
        // looping on it would only hold the slot.
        let pool_was_replaced = self.pool_generation.load(Ordering::SeqCst) != generation_at_start;
        if pool_was_replaced && matches!(&result, Ok(response) if !response.success) {
            // The old context's tab lives in the dead browser, so there is nothing to close; the
            // guard would only look for it in the new pool and find nothing.
            drop(always_new_guard);

            match self
                .acquire_context_with_recovery(start_time, &ray_id, &proxy_params, quarantine_origin.as_deref())
                .await
            {
                Ok(fresh_context) => {
                    info!(
                        "Retrying with context {} from the recreated pool",
                        fresh_context.metadata.id
                    );
                    // Re-record: the span must name the context that produced the response.
                    let span = tracing::Span::current();
                    span.record("context_id", fresh_context.metadata.id.to_string().as_str());
                    if let Some(proxy_host) = fresh_context.proxy_host.as_deref() {
                        span.record("proxy_host", proxy_host);
                    }

                    always_new_guard =
                        self.always_new_guard_for(is_always_new, &fresh_context, &ray_id);
                    result = self
                        .scrape_page_internal(&req, fresh_context, true, &ray_id)
                        .await;
                }
                Err(response) => {
                    self.record_failed_if_5xxx(response.get_ref());
                    return Ok(response);
                }
            }
        }
        // The scrape is finished and its response is in hand, so the AlwaysNew context can go.
        drop(always_new_guard);

        // Update metrics
        match &result {
            Ok(response) => {
                // Pool gauges (contexts/slots) are refreshed on each Prometheus scrape
                self.record_failed_if_5xxx(response);
                let hash = content_hash(&response.content);

                info!(
                    "Request OK: ScrapePageResponse {{ success: {}, status_code: {}, content_sha256: {}, content_length: {}, error_message: {:?}, error_code: {}, execution_time_ms: {}, context_id: {} }}",
                    response.success,
                    response.status_code,
                    hash,
                    response.content.len(),
                    response.error_message,
                    response.error_code,
                    response.execution_time_ms,
                    response.context_id
                );
            }
            Err(status) => {
                self.failed_requests.fetch_add(1, Ordering::SeqCst);
                self.metrics
                    .requests_failed
                    .with_label_values(&[&self.config.scope.name])
                    .inc();
                error!("Request FAILED: {:?}", status);
            }
        }

        result.map(Response::new)
        }
        .instrument(span)
        .await
    }

    async fn health_check(
        &self,
        _request: Request<()>,
    ) -> Result<Response<HealthCheckResponse>, Status> {
        let is_ready = self.is_ready.load(std::sync::atomic::Ordering::SeqCst);
        let is_terminating = self.cancellation_token.is_cancelled();

        Ok(Response::new(HealthCheckResponse {
            healthy: is_ready && !is_terminating,
            message: if is_terminating {
                "Worker is terminating".to_string()
            } else if !is_ready {
                "Worker is not ready".to_string()
            } else {
                format!("Worker healthy for scope: {}", self.config.scope.name)
            },
        }))
    }

    async fn get_stats(
        &self,
        _request: Request<()>,
    ) -> Result<Response<WorkerStatsResponse>, Status> {
        let browser_pool = self.browser_pool.read().await;
        let stats = browser_pool.get_stats().await;

        let success_count = self.total_requests.load(Ordering::SeqCst)
            - self.failed_requests.load(Ordering::SeqCst);
        let total_count = self.total_requests.load(Ordering::SeqCst);

        let success_rate = if total_count > 0 {
            success_count as f64 / total_count as f64
        } else {
            1.0
        };

        Ok(Response::new(WorkerStatsResponse {
            scope_name: self.config.scope.name.clone(),
            pod_name: self.config.pod_name.clone(),
            pod_ip: self.config.pod_ip.clone(),
            total_contexts: stats.total_contexts as u32,
            available_slots: stats.available_slots as u32,
            active_requests: stats.active_requests as u32,
            total_requests: stats.total_requests,
            total_contexts_created: stats.total_contexts_created,
            total_contexts_recycled: stats.total_contexts_recycled,
            success_rate,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// The classifier must fire on the proxy path only. Origin-side failures share the same
    /// event and the same shape, and mistaking one for the other would blame the proxy for a
    /// site being down — or, worse, hide a site outage behind a "retry, it's the proxy" code.
    #[test]
    fn proxy_errors_are_told_apart_from_origin_errors() {
        assert!(is_proxy_error("net::ERR_TUNNEL_CONNECTION_FAILED"));
        assert!(is_proxy_error("net::ERR_PROXY_CONNECTION_FAILED"));
        assert!(is_proxy_error(
            "Navigate failed: net::ERR_TUNNEL_CONNECTION_FAILED"
        ));

        assert!(!is_proxy_error("net::ERR_FAILED"));
        assert!(!is_proxy_error("net::ERR_CONNECTION_REFUSED"));
        assert!(!is_proxy_error("net::ERR_NAME_NOT_RESOLVED"));
        assert!(!is_proxy_error("net::ERR_ABORTED"));
        assert!(!is_proxy_error(""));
    }

    #[test]
    fn proxy_failures_collapse_duplicates_and_cap_distinct_kinds() {
        let mut failures = ProxyFailures::default();
        for _ in 0..4 {
            failures.record("Script net::ERR_TUNNEL_CONNECTION_FAILED".to_string());
        }
        failures.record("Stylesheet net::ERR_PROXY_CONNECTION_FAILED".to_string());

        assert_eq!(failures.total, 5);
        assert_eq!(
            failures.summary(),
            "Script net::ERR_TUNNEL_CONNECTION_FAILED (x4), \
             Stylesheet net::ERR_PROXY_CONNECTION_FAILED"
        );

        // Past the cap only the total grows, so a page failing every resource cannot grow the
        // log line without bound.
        for i in 0..50 {
            failures.record(format!("Kind{} net::ERR_TUNNEL_CONNECTION_FAILED", i));
        }
        assert_eq!(failures.total, 55);
        assert_eq!(failures.by_kind.len(), MAX_PROXY_FAILURE_KINDS);
    }

    /// A pool slot with no browser behind it: the busy guard only touches metadata.
    fn test_context(busy: bool) -> Arc<BrowserContext> {
        let metadata = browser_hive_common::BrowserContextMetadata::new();
        metadata.is_busy.store(busy, Ordering::SeqCst);
        Arc::new(BrowserContext {
            metadata,
            tab: Arc::new(tokio::sync::Mutex::new(None)),
            cdp_context_id: None,
            proxy_host: None,
            site: Default::default(),
        })
    }

    /// A full pool is load, not breakage: it must not move the failure metric, because an
    /// operator paging on `requests_failed` would be paged for a scope that is merely busy.
    #[test]
    fn capacity_exhausted_is_not_counted_as_a_failure() {
        assert!(!counts_as_failure(ErrorCode::CapacityExhausted as i32));
    }

    /// The rest of the 5xxx range keeps its meaning, and 4xxx stays uncounted.
    #[test]
    fn failure_counting_covers_the_rest_of_5xxx_only() {
        for code in [
            ErrorCode::BrowserError as i32,
            ErrorCode::NetworkError as i32,
            ErrorCode::ContextCreationFailed as i32,
            ErrorCode::Terminating as i32,
            ErrorCode::ProxyError as i32,
        ] {
            assert!(
                counts_as_failure(code),
                "expected {code} to count as a failure"
            );
        }
        for code in [
            0,
            ErrorCode::InvalidUrl as i32,
            ErrorCode::SessionNotFound as i32,
            ErrorCode::SessionBusy as i32,
            ErrorCode::SelectorNotFound as i32,
            ErrorCode::SkipSelectorFound as i32,
            ErrorCode::Unknown as i32,
        ] {
            assert!(
                !counts_as_failure(code),
                "expected {code} not to count as a failure"
            );
        }
    }

    #[test]
    fn busy_guard_rejects_a_context_that_is_already_busy() {
        assert!(ContextBusyGuard::new(&test_context(true)).is_err());
    }

    /// AlwaysNew contexts arrive pre-marked busy from `create_always_new_context`, so the
    /// guard must adopt the flag. Using `new` here would reject a perfectly valid context.
    #[test]
    fn busy_guard_adopts_a_pre_marked_context_and_clears_it_on_drop() {
        let context = test_context(true);

        {
            let _guard = ContextBusyGuard::adopt(&context);
            assert!(
                context.metadata.is_busy.load(Ordering::SeqCst),
                "stays busy while in scope"
            );
        }

        assert!(
            !context.metadata.is_busy.load(Ordering::SeqCst),
            "adopted flag is cleared on drop, so the context becomes reclaimable"
        );
    }

    /// Idle time must be measured from the **end** of a request. The handler stamps
    /// `last_used_at` when the request starts, so without the guard's re-stamp a request longer
    /// than `max_idle_time` would look idle the instant it finished — and in `dedicated`, where
    /// the idle timeout removes the context, that tears down the session of a working client.
    #[tokio::test]
    async fn busy_guard_restamps_last_used_at_when_the_request_ends() {
        let context = test_context(false);
        let started_at = Instant::now();
        *context.metadata.last_used_at.lock().await = started_at;

        {
            let _guard = ContextBusyGuard::new(&context).expect("context is idle");
            // Stand in for a request that takes longer than the idle timeout.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(
            *context.metadata.last_used_at.lock().await > started_at,
            "the stamp must move to the end of the request, not stay at its start"
        );
    }

    #[test]
    fn cross_site_redirect_is_flagged_only_across_registrable_domains() {
        // Same host / same page → not a redirect.
        assert_eq!(
            cross_site_redirect_target("https://example.com/a", "https://example.com/b"),
            None
        );
        // Subdomains of the same eTLD+1 are the SAME site → allowed.
        assert_eq!(
            cross_site_redirect_target("https://www.example.com/", "https://shop.example.com/"),
            None
        );
        assert_eq!(
            cross_site_redirect_target("https://example.com/", "https://www.example.com/"),
            None
        );
        // Different registrable domain → flagged, returning the landing domain.
        assert_eq!(
            cross_site_redirect_target("https://example.com/", "https://evil.org/login"),
            Some("evil.org".to_string())
        );
        // Multi-label public suffix (eTLD) must not be mis-split: these are the SAME site.
        assert_eq!(
            cross_site_redirect_target("https://www.example.co.uk/", "https://shop.example.co.uk/"),
            None
        );
        // …but a different eTLD+1 under the same ccTLD is still cross-site.
        assert_eq!(
            cross_site_redirect_target("https://example.co.uk/", "https://other.co.uk/"),
            Some("other.co.uk".to_string())
        );
        // Unparseable / hostless inputs err toward "not a redirect".
        assert_eq!(
            cross_site_redirect_target("not a url", "https://example.com/"),
            None
        );
        assert_eq!(cross_site_redirect_target("https://example.com/", ""), None);
    }
}
