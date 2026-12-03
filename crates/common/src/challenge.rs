//! Waiting out an anti-bot challenge instead of returning its page.
//!
//! Some anti-bot systems answer the first request with a challenge page (typically HTTP 403) whose
//! JavaScript proves the visitor is a browser and then **navigates the main frame again** — often a
//! form POST to the same URL — to the real document. Returning the first page, as the `network_idle`
//! early exit does for 403, returns the challenge; waiting the whole timeout for every request
//! would cost the scopes that never see one.
//!
//! The decision is split in three:
//! - **What is a challenge** is decided by the scope's [`ChallengeDetector`]s, never by a status
//!   list: a 403 is just as often a hard block, and a challenge is recognisable only by vendor
//!   markers (a response header, usually). The base ships the generic [`HeaderChallengeDetector`]
//!   and names no vendor — which headers mean "challenge" is the deployment's call.
//! - **What to do about it** is the matching detector's too: [`ChallengeDetector::resolve`]
//!   (default [`passive_wait`]: a *new* main-frame document that no detector flags, read from the
//!   response observer through a [`MainDocumentProbe`] — nothing is evaluated in the page while the
//!   challenge runs, so the wait adds no fingerprint of its own) and
//!   [`ChallengeDetector::on_unresolved`] (default: run the strategy anyway).
//! - **How long to wait** is the request's `challenge_timeout_ms`, spent inside its wait budget.
//!
//! With no detector nothing here runs; with no window and no detector that exits
//! ([`OnUnresolved::Exit`]) neither does the phase, and the request takes exactly the path it took
//! before this module existed — only the final document is classified for the metric.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use headless_chrome::Tab;
use tokio_cancellation_ext::{check_cancellation, CancellationToken};

/// Wire-level facts of one main-frame document response, as the response observer captured them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MainDocument {
    /// HTTP status (0 if unknown).
    pub status: u32,
    /// Response headers as CDP delivers them: names in the server's own case, a repeated header
    /// as one entry with its values joined by `\n`.
    pub headers: HashMap<String, String>,
    /// URL of the response.
    pub url: String,
}

impl MainDocument {
    pub fn new(status: u32, headers: HashMap<String, String>, url: String) -> Self {
        Self {
            status,
            headers,
            url,
        }
    }

    /// Value of a header, looked up case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Whether the document is JSON (`Content-Type: application/json`, parameters and case
    /// ignored). Such a document has no DOM to render or search: selectors are skipped and its raw
    /// body is returned instead of the browser's HTML wrapper around it.
    pub fn is_json(&self) -> bool {
        self.header("content-type").is_some_and(|value| {
            value.split(';').next().is_some_and(|media_type| {
                media_type.trim().eq_ignore_ascii_case("application/json")
            })
        })
    }
}

/// Recognises an anti-bot challenge in a main-frame document and decides what the wait does
/// about it.
///
/// Only [`is_challenge`](Self::is_challenge) and [`name`](Self::name) are required; the defaults of
/// the other two reproduce the plain behaviour — wait passively for the challenge's own JavaScript
/// to pass it, then run the wait strategy whatever happened. A vendor whose page nothing can lift
/// (a hard block, an interactive CAPTCHA) is still a challenge: its detector makes
/// [`resolve`](Self::resolve) fail at once and [`on_unresolved`](Self::on_unresolved) return
/// [`OnUnresolved::Exit`], so the request returns that page instead of spending its budget on it.
pub trait ChallengeDetector: Send + Sync {
    /// Whether the document is this detector's challenge. Must be cheap and must not block: it is
    /// also called on the CDP event thread for every main-frame document of a request.
    fn is_challenge(&self, doc: &MainDocument) -> bool;

    /// Name for logs and the `challenge_detector` span field.
    fn name(&self) -> &str;

    /// Tries to get past the challenge this detector flagged, within `ctx.window`, and returns
    /// [`ChallengeOutcome::Passed`] or [`ChallengeOutcome::Failed`]. Blocking: it runs on the
    /// blocking pool, inside the request's wait budget, and must return once the window is spent
    /// or the token is cancelled. The default is [`passive_wait`]. The window may be zero (the
    /// request asked for none and the detector exits on an unresolved challenge): then the
    /// default fails at once unless the challenge has already been replaced.
    fn resolve(&self, ctx: &ChallengeContext) -> Result<ChallengeOutcome> {
        passive_wait(ctx)
    }

    /// What follows when [`resolve`](Self::resolve) returns [`ChallengeOutcome::Failed`].
    fn on_unresolved(&self) -> OnUnresolved {
        OnUnresolved::Continue
    }
}

/// What the wait does after a challenge was not passed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnUnresolved {
    /// Run the wait strategy on the page as it stands with what is left of the budget. The
    /// default, because a challenge may still pass by itself while the strategy waits for its
    /// `wait_selector` (recorded as `passed_unwaited` when no window was spent, and as
    /// `passed_late` after a window that ran out).
    #[default]
    Continue,
    /// Return the page at once — no JSON check, no strategy, no selectors — so the client gets the
    /// challenge page with the origin's own `status_code`, as for the 403/429 early exit. Opt in
    /// per vendor, once waiting is known to be useless. A scope with such a detector runs the
    /// challenge phase even for requests that ask for no window.
    Exit,
}

/// What a detector's [`ChallengeDetector::resolve`] gets to work with. Fields are added over time,
/// so it is built only by the caller of the phase and read by detectors.
#[non_exhaustive]
pub struct ChallengeContext<'a> {
    /// The document the detector flagged.
    pub document: &'a DocumentSnapshot,
    /// The response observer: later main-frame documents show up here.
    pub probe: &'a dyn MainDocumentProbe,
    /// Every detector of the scope: a page is past the challenge only when none flags it.
    pub detectors: &'a [Arc<dyn ChallengeDetector>],
    /// How long the request allows for the challenge; zero when it asked for no window.
    pub window: Duration,
    /// The page, for a resolver that has to act on it. `None` only where there is no browser
    /// (unit tests).
    pub tab: Option<&'a Arc<Tab>>,
    pub cancellation_token: &'a CancellationToken,
}

impl<'a> ChallengeContext<'a> {
    pub fn new(
        document: &'a DocumentSnapshot,
        probe: &'a dyn MainDocumentProbe,
        detectors: &'a [Arc<dyn ChallengeDetector>],
        window: Duration,
        cancellation_token: &'a CancellationToken,
    ) -> Self {
        Self {
            document,
            probe,
            detectors,
            window,
            tab: None,
            cancellation_token,
        }
    }

    pub fn with_tab(mut self, tab: &'a Arc<Tab>) -> Self {
        self.tab = Some(tab);
        self
    }
}

/// Flags a document carrying any of the configured headers — with the given value, compared
/// case-insensitively, or with any value when the value is `None`. Header names are
/// case-insensitive, as in HTTP. A repeated header (values joined by `\n`) matches when any of its
/// values does. Resolves with the default passive wait and continues when it fails.
#[derive(Debug, Clone)]
pub struct HeaderChallengeDetector {
    rules: Vec<(String, Option<String>)>,
    name: String,
}

impl HeaderChallengeDetector {
    pub fn new(rules: Vec<(String, Option<String>)>) -> Self {
        Self {
            rules,
            name: "header".to_string(),
        }
    }

    /// Replaces the default name `header`, to tell several header detectors apart on the span.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
}

impl ChallengeDetector for HeaderChallengeDetector {
    fn is_challenge(&self, doc: &MainDocument) -> bool {
        self.rules.iter().any(|(name, expected)| {
            doc.header(name).is_some_and(|value| match expected {
                None => true,
                Some(expected) => value
                    .split('\n')
                    .any(|v| v.trim().eq_ignore_ascii_case(expected.trim())),
            })
        })
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// The latest main-frame document of the current navigation, as seen by the response observer.
#[derive(Debug, Clone)]
pub struct DocumentSnapshot {
    /// 1 for the first document response of the request, incremented for every later one
    /// (a redirect hop, a reload, the navigation that follows a passed challenge).
    pub seq: u64,
    /// Whether the document's body finished loading (or failed): by then it has replaced the
    /// previous document in the frame, so the page can be waited on and read.
    pub loaded: bool,
    pub doc: MainDocument,
}

/// Read access to the response observer, implemented by the worker. Must be cheap: it is polled
/// every [`CHALLENGE_POLL_INTERVAL`] while a challenge runs.
pub trait MainDocumentProbe: Send + Sync {
    /// `None` until the first main-frame document response arrives.
    fn latest(&self) -> Option<DocumentSnapshot>;
}

/// How often the probe is read while waiting. A read is a mutex lock, not a CDP call.
pub const CHALLENGE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What happened to a request's challenge; the `challenge` label of the page-request metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChallengeOutcome {
    /// No document of the request was a challenge.
    None,
    /// A challenge was replaced by a document no detector flags within the window.
    Passed,
    /// A challenge was still in place when the window ran out.
    Failed,
    /// The final document is a challenge that was not waited on (no window).
    Skipped,
    /// An earlier document was a challenge and the final one is not, with no window spent: the
    /// challenge passed by itself while the wait strategy ran. The evidence that a vendor's
    /// detector must keep [`OnUnresolved::Continue`].
    PassedUnwaited,
    /// The window ran out on a challenge whose detector continues, and the final document is not
    /// a challenge: it passed after the window, while the wait strategy ran.
    PassedLate,
}

impl ChallengeOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::PassedUnwaited => "passed_unwaited",
            Self::PassedLate => "passed_late",
        }
    }
}

/// Whether any detector flags the document.
pub fn is_challenge(detectors: &[Arc<dyn ChallengeDetector>], doc: &MainDocument) -> bool {
    detectors.iter().any(|d| d.is_challenge(doc))
}

/// The first detector, in configuration order, that flags the document.
pub fn matching_detector<'a>(
    detectors: &'a [Arc<dyn ChallengeDetector>],
    doc: &MainDocument,
) -> Option<&'a Arc<dyn ChallengeDetector>> {
    detectors.iter().find(|d| d.is_challenge(doc))
}

/// The default [`ChallengeDetector::resolve`]: waits for the challenge's own JavaScript to replace
/// it. `Passed` on the first document *later* than `ctx.document` that is loaded and flagged by no
/// detector, `Failed` when the window ends first — a new document that is still a challenge (a
/// challenge reloading itself) keeps the wait going. Reads only the probe: nothing is evaluated in
/// the page while the challenge runs.
pub fn passive_wait(ctx: &ChallengeContext) -> Result<ChallengeOutcome> {
    let start = Instant::now();
    let first_seq = ctx.document.seq;
    // The last document seen, for the `failed` log line: whether the challenge ever navigated.
    let mut last = (first_seq, ctx.document.doc.status, ctx.document.loaded);
    loop {
        check_cancellation(ctx.cancellation_token, "challenge")?;
        if let Some(snapshot) = ctx.probe.latest() {
            last = (snapshot.seq, snapshot.doc.status, snapshot.loaded);
            if snapshot.seq > first_seq
                && snapshot.loaded
                && !is_challenge(ctx.detectors, &snapshot.doc)
            {
                tracing::info!(
                    "Challenge passed after {:?}: HTTP {} {}",
                    start.elapsed(),
                    snapshot.doc.status,
                    snapshot.doc.url
                );
                return Ok(ChallengeOutcome::Passed);
            }
        }
        if start.elapsed() >= ctx.window {
            if !ctx.window.is_zero() {
                // 0 later documents: the challenge never submitted (the browser did not pass its
                // client-side checks); later ones still flagged: the vendor rejected it.
                let (seq, status, loaded) = last;
                tracing::info!(
                    "Challenge not passed within {:?}: {} later document(s), last HTTP {} loaded={}",
                    ctx.window,
                    seq.saturating_sub(first_seq),
                    status,
                    loaded
                );
            }
            return Ok(ChallengeOutcome::Failed);
        }
        std::thread::sleep(CHALLENGE_POLL_INTERVAL.min(ctx.window.saturating_sub(start.elapsed())));
    }
}

/// The challenge phase's result, when the request's page was a challenge that was dealt with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChallengeVerdict {
    pub outcome: ChallengeOutcome,
    /// Name of the detector that flagged the page.
    pub detector: String,
    /// The challenge was not passed and its detector says [`OnUnresolved::Exit`]: the wait ends
    /// here, without the strategy.
    pub exit: bool,
}

/// Whether a request needs the challenge phase: a scope with detectors, and either a window or a
/// detector that exits on an unresolved challenge (which must see the page even with no window).
pub fn challenge_phase_needed(detectors: &[Arc<dyn ChallengeDetector>], window: Duration) -> bool {
    !detectors.is_empty() && (!window.is_zero() || has_exit_detector(detectors))
}

fn has_exit_detector(detectors: &[Arc<dyn ChallengeDetector>]) -> bool {
    detectors
        .iter()
        .any(|d| d.on_unresolved() == OnUnresolved::Exit)
}

/// Runs the challenge phase: waits for the first main document, finds the detector that flags it
/// and lets that detector [`resolve`](ChallengeDetector::resolve) it within `window`.
///
/// `None` means no verdict, and the request goes on to the strategy as if the phase had not run:
/// the phase is not needed ([`challenge_phase_needed`]), no document arrived, the document is not
/// a challenge, or it is one whose detector continues anyway and the request asked for no window
/// (it is classified on the final document then, as `skipped` or `passed_unwaited`).
///
/// The first document is awaited for the window — or for the whole `budget` when a detector of
/// the scope exits, since with no window that detector would otherwise never see the page. The
/// strategy has to wait for that response anyway, and the caller starts its clock this much
/// later, so the request's budget is unchanged. The window counts from the start of the phase
/// (the first document included), so the phase lasts at most `max(window, budget)`.
/// Blocking: call it from the blocking pool.
pub fn run_challenge_phase(
    probe: &dyn MainDocumentProbe,
    tab: Option<&Arc<Tab>>,
    detectors: &[Arc<dyn ChallengeDetector>],
    window: Duration,
    budget: Duration,
    cancellation_token: &CancellationToken,
) -> Result<Option<ChallengeVerdict>> {
    if !challenge_phase_needed(detectors, window) {
        return Ok(None);
    }
    let start = Instant::now();
    let first_document_timeout = if has_exit_detector(detectors) {
        budget.max(window)
    } else {
        window
    };
    let Some(first) = first_document(probe, first_document_timeout, cancellation_token)? else {
        return Ok(None);
    };
    let Some(detector) = matching_detector(detectors, &first.doc) else {
        return Ok(None);
    };
    let on_unresolved = detector.on_unresolved();
    if window.is_zero() && on_unresolved == OnUnresolved::Continue {
        return Ok(None);
    }
    // The window counts from the start of the phase, so the phase never outlasts the larger of
    // the window and the budget, and the request's hard timeout still holds.
    let window = window.saturating_sub(start.elapsed());
    tracing::info!(
        "Challenge detected by '{}' (HTTP {}); resolving within {:?}",
        detector.name(),
        first.doc.status,
        window
    );
    let mut ctx = ChallengeContext::new(&first, probe, detectors, window, cancellation_token);
    if let Some(tab) = tab {
        ctx = ctx.with_tab(tab);
    }
    let outcome = detector.resolve(&ctx)?;
    let exit = outcome == ChallengeOutcome::Failed && on_unresolved == OnUnresolved::Exit;
    if exit {
        tracing::info!(
            "Challenge not passed and '{}' exits - wait strategy and selectors skipped",
            detector.name()
        );
    }
    Ok(Some(ChallengeVerdict {
        outcome,
        detector: detector.name().to_string(),
        exit,
    }))
}

/// The request's challenge outcome and the name of the detector it is attributed to, from the
/// challenge phase's verdict, the final document and the name of the detector that flagged any
/// earlier document (`flagged_by`, kept by the response observer).
///
/// With a verdict, the verdict stands — except a `Failed` one whose detector continued
/// (`exit == false`) and whose final document no detector flags: the challenge passed after the
/// window, while the strategy ran, and is `PassedLate` (an exiting verdict ended the request on
/// the challenge page, so it stays `Failed`). Without a verdict, a final document that is a
/// challenge is `Skipped`; one that is not, after a challenge was seen, is `PassedUnwaited`;
/// anything else is `None`.
pub fn classify_challenge(
    detectors: &[Arc<dyn ChallengeDetector>],
    verdict: Option<ChallengeVerdict>,
    final_document: &MainDocument,
    flagged_by: Option<String>,
) -> (ChallengeOutcome, Option<String>) {
    let final_flagged_by = matching_detector(detectors, final_document);
    match verdict {
        Some(v)
            if v.outcome == ChallengeOutcome::Failed && !v.exit && final_flagged_by.is_none() =>
        {
            (ChallengeOutcome::PassedLate, Some(v.detector))
        }
        Some(v) => (v.outcome, Some(v.detector)),
        None => match final_flagged_by {
            Some(d) => (ChallengeOutcome::Skipped, Some(d.name().to_string())),
            None if flagged_by.is_some() => (ChallengeOutcome::PassedUnwaited, flagged_by),
            None => (ChallengeOutcome::None, None),
        },
    }
}

/// The first main-frame document the probe reports within `timeout`.
fn first_document(
    probe: &dyn MainDocumentProbe,
    timeout: Duration,
    cancellation_token: &CancellationToken,
) -> Result<Option<DocumentSnapshot>> {
    let start = Instant::now();
    loop {
        check_cancellation(cancellation_token, "challenge")?;
        if let Some(snapshot) = probe.latest() {
            return Ok(Some(snapshot));
        }
        if start.elapsed() >= timeout {
            return Ok(None);
        }
        std::thread::sleep(CHALLENGE_POLL_INTERVAL.min(timeout.saturating_sub(start.elapsed())));
    }
}

/// When the latest main document is JSON, waits until its body has arrived (at most `budget`) and
/// returns `true`: there is nothing left to wait for, since a JSON document runs no script and
/// holds no element a selector could find. Returns `false` at once for any other document, and
/// when none has been observed. Blocking, like [`run_challenge_phase`]; call it after that, so a
/// challenge that navigates to JSON is judged by the document that replaced it.
pub fn wait_for_json_body(
    probe: &dyn MainDocumentProbe,
    budget: Duration,
    cancellation_token: &CancellationToken,
) -> Result<bool> {
    let start = Instant::now();
    loop {
        check_cancellation(cancellation_token, "json body")?;
        match probe.latest() {
            Some(snapshot) if snapshot.doc.is_json() => {
                if snapshot.loaded {
                    return Ok(true);
                }
                if start.elapsed() >= budget {
                    tracing::warn!("JSON body still loading after {:?}", budget);
                    return Ok(true);
                }
            }
            _ => return Ok(false),
        }
        std::thread::sleep(CHALLENGE_POLL_INTERVAL.min(budget.saturating_sub(start.elapsed())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn doc(status: u32, headers: &[(&str, &str)]) -> MainDocument {
        MainDocument::new(
            status,
            headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            "https://site.test/".into(),
        )
    }

    fn detector() -> Vec<Arc<dyn ChallengeDetector>> {
        vec![Arc::new(HeaderChallengeDetector::new(vec![(
            "X-Challenge".into(),
            Some("challenge".into()),
        )]))]
    }

    /// Plays a scripted sequence of snapshots: each `latest()` call returns the next one, and the
    /// last one sticks.
    struct Script(Mutex<Vec<Option<DocumentSnapshot>>>);

    impl Script {
        fn new(mut steps: Vec<Option<DocumentSnapshot>>) -> Self {
            steps.reverse();
            Self(Mutex::new(steps))
        }
    }

    impl MainDocumentProbe for Script {
        fn latest(&self) -> Option<DocumentSnapshot> {
            let mut steps = self.0.lock().unwrap();
            if steps.len() > 1 {
                steps.pop().unwrap()
            } else {
                steps.last().cloned().flatten()
            }
        }
    }

    fn snap(seq: u64, loaded: bool, doc: MainDocument) -> Option<DocumentSnapshot> {
        Some(DocumentSnapshot { seq, loaded, doc })
    }

    /// Runs the phase with a window and a first-document budget, both in milliseconds.
    fn phase(
        steps: Vec<Option<DocumentSnapshot>>,
        detectors: &[Arc<dyn ChallengeDetector>],
        window_ms: u64,
        budget_ms: u64,
    ) -> Option<ChallengeVerdict> {
        run_challenge_phase(
            &Script::new(steps),
            None,
            detectors,
            Duration::from_millis(window_ms),
            Duration::from_millis(budget_ms),
            &CancellationToken::new(),
        )
        .unwrap()
    }

    /// The default detector with a window and a budget of `window_ms`.
    fn run(steps: Vec<Option<DocumentSnapshot>>, window_ms: u64) -> Option<ChallengeOutcome> {
        phase(steps, &detector(), window_ms, window_ms).map(|v| v.outcome)
    }

    fn verdict(outcome: ChallengeOutcome, detector: &str, exit: bool) -> Option<ChallengeVerdict> {
        Some(ChallengeVerdict {
            outcome,
            detector: detector.to_string(),
            exit,
        })
    }

    /// Flags what `HeaderChallengeDetector` flags, keeps the default `resolve` and exits when the
    /// challenge is not passed.
    struct Exiting(HeaderChallengeDetector);

    impl ChallengeDetector for Exiting {
        fn is_challenge(&self, doc: &MainDocument) -> bool {
            self.0.is_challenge(doc)
        }
        fn name(&self) -> &str {
            "exiting"
        }
        fn on_unresolved(&self) -> OnUnresolved {
            OnUnresolved::Exit
        }
    }

    /// A vendor no waiting can pass: fails at once and exits.
    struct Hopeless(HeaderChallengeDetector);

    impl ChallengeDetector for Hopeless {
        fn is_challenge(&self, doc: &MainDocument) -> bool {
            self.0.is_challenge(doc)
        }
        fn name(&self) -> &str {
            "hopeless"
        }
        fn resolve(&self, _ctx: &ChallengeContext) -> Result<ChallengeOutcome> {
            Ok(ChallengeOutcome::Failed)
        }
        fn on_unresolved(&self) -> OnUnresolved {
            OnUnresolved::Exit
        }
    }

    fn header_rule(name: &str) -> HeaderChallengeDetector {
        HeaderChallengeDetector::new(vec![(name.into(), None)])
    }

    fn exiting() -> Vec<Arc<dyn ChallengeDetector>> {
        vec![Arc::new(Exiting(header_rule("x-challenge")))]
    }

    fn hopeless() -> Vec<Arc<dyn ChallengeDetector>> {
        vec![Arc::new(Hopeless(header_rule("x-captcha")))]
    }

    fn challenge() -> MainDocument {
        doc(403, &[("x-challenge", "challenge")])
    }

    #[test]
    fn json_is_recognised_by_media_type_only() {
        assert!(doc(200, &[("content-type", "application/json")]).is_json());
        assert!(doc(200, &[("Content-Type", "Application/JSON; charset=utf-8")]).is_json());
        assert!(!doc(200, &[("content-type", "text/html; charset=utf-8")]).is_json());
        assert!(!doc(200, &[("content-type", "application/problem+json")]).is_json());
        assert!(!doc(200, &[]).is_json());
    }

    fn json_ready(steps: Vec<Option<DocumentSnapshot>>, budget_ms: u64) -> bool {
        wait_for_json_body(
            &Script::new(steps),
            Duration::from_millis(budget_ms),
            &CancellationToken::new(),
        )
        .unwrap()
    }

    #[test]
    fn json_body_is_waited_for_until_loaded() {
        let json = doc(200, &[("content-type", "application/json")]);
        assert!(json_ready(
            vec![snap(1, false, json.clone()), snap(1, true, json.clone())],
            5_000
        ));
        // Still loading when the budget runs out: nothing else to wait for either.
        assert!(json_ready(vec![snap(1, false, json)], 150));
    }

    #[test]
    fn json_wait_returns_at_once_for_other_documents() {
        assert!(!json_ready(
            vec![snap(1, false, doc(200, &[("content-type", "text/html")]))],
            5_000
        ));
        assert!(!json_ready(vec![None], 5_000));
    }

    #[test]
    fn header_detector_matches_names_and_values_case_insensitively() {
        let d = &detector()[0];
        assert!(d.is_challenge(&doc(403, &[("x-challenge", "Challenge")])));
        assert!(d.is_challenge(&doc(403, &[("X-CHALLENGE", "other\nchallenge")])));
        assert!(!d.is_challenge(&doc(403, &[("x-challenge", "block")])));
        assert!(!d.is_challenge(&doc(403, &[])));
        let any_value = HeaderChallengeDetector::new(vec![("x-challenge".into(), None)]);
        assert!(any_value.is_challenge(&doc(200, &[("X-Challenge", "")])));
    }

    #[test]
    fn a_page_that_is_not_a_challenge_returns_at_once() {
        let start = Instant::now();
        assert_eq!(run(vec![snap(1, false, doc(403, &[]))], 5_000), None);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_later_loaded_non_challenge_document_passes() {
        let steps = vec![
            None,
            snap(1, false, challenge()),
            snap(1, true, challenge()),
            // A new document that has not finished loading is not the page yet.
            snap(2, false, doc(200, &[])),
            snap(2, true, doc(200, &[])),
        ];
        assert_eq!(
            phase(steps, &detector(), 5_000, 5_000),
            verdict(ChallengeOutcome::Passed, "header", false)
        );
    }

    #[test]
    fn a_challenge_replaced_by_another_challenge_keeps_waiting_until_the_window_ends() {
        let steps = vec![snap(1, true, challenge()), snap(2, true, challenge())];
        let start = Instant::now();
        assert_eq!(run(steps, 300), Some(ChallengeOutcome::Failed));
        assert!(start.elapsed() >= Duration::from_millis(300));
    }

    #[test]
    fn no_document_within_the_window_is_no_verdict() {
        assert_eq!(run(vec![None], 200), None);
    }

    #[test]
    fn cancellation_ends_the_wait() {
        let token = CancellationToken::new();
        token.cancel();
        assert!(run_challenge_phase(
            &Script::new(vec![snap(1, true, challenge())]),
            None,
            &detector(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            &token,
        )
        .is_err());
    }

    /// The default path: no window and no detector that exits — the phase does not run, so the
    /// strategy starts exactly as before and the final document is classified afterwards.
    #[test]
    fn with_no_window_and_no_exiting_detector_the_phase_does_not_run() {
        assert!(!challenge_phase_needed(&detector(), Duration::ZERO));
        assert!(!challenge_phase_needed(&[], Duration::from_secs(5)));
        assert!(challenge_phase_needed(&detector(), Duration::from_secs(5)));
        assert!(challenge_phase_needed(&exiting(), Duration::ZERO));
        let start = Instant::now();
        assert_eq!(run(vec![snap(1, true, challenge())], 0), None);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// A detector that continues has nothing to do with no window, even in a scope where another
    /// detector exits.
    #[test]
    fn a_continuing_detector_with_no_window_gives_no_verdict() {
        let mut detectors = hopeless();
        detectors.extend(detector());
        assert_eq!(
            phase(vec![snap(1, true, challenge())], &detectors, 0, 5_000),
            None
        );
    }

    #[test]
    fn an_exiting_detector_exits_with_no_window() {
        let start = Instant::now();
        assert_eq!(
            phase(vec![snap(1, false, challenge())], &exiting(), 0, 5_000),
            verdict(ChallengeOutcome::Failed, "exiting", true)
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// With no window the exiting detector still sees the page: the first document is awaited for
    /// the whole budget, not for the (zero) window.
    #[test]
    fn an_exiting_detector_waits_for_the_first_document() {
        let steps = vec![None, None, snap(1, false, challenge())];
        assert_eq!(
            phase(steps, &exiting(), 0, 5_000),
            verdict(ChallengeOutcome::Failed, "exiting", true)
        );
        // No document within the budget: no verdict, nothing to exit on.
        assert_eq!(phase(vec![None], &exiting(), 0, 150), None);
    }

    /// Time spent waiting for the first document comes out of the window.
    #[test]
    fn the_window_includes_the_wait_for_the_first_document() {
        // ~500 ms without a document, then a challenge that never passes: the phase ends at the
        // 600 ms window, not 600 ms after the document arrived (~1.1 s).
        let mut steps = vec![None; 5];
        steps.push(snap(1, true, challenge()));
        let start = Instant::now();
        assert_eq!(
            phase(steps, &exiting(), 600, 5_000),
            verdict(ChallengeOutcome::Failed, "exiting", true)
        );
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(600));
        assert!(elapsed < Duration::from_millis(950), "{elapsed:?}");
    }

    #[test]
    fn an_exiting_detector_exits_after_the_window() {
        let steps = vec![snap(1, true, challenge())];
        let start = Instant::now();
        assert_eq!(
            phase(steps, &exiting(), 300, 5_000),
            verdict(ChallengeOutcome::Failed, "exiting", true)
        );
        assert!(start.elapsed() >= Duration::from_millis(300));
    }

    #[test]
    fn an_exiting_detector_does_not_exit_on_a_passed_challenge() {
        let steps = vec![snap(1, true, challenge()), snap(2, true, doc(200, &[]))];
        assert_eq!(
            phase(steps, &exiting(), 5_000, 5_000),
            verdict(ChallengeOutcome::Passed, "exiting", false)
        );
    }

    #[test]
    fn a_continuing_detector_does_not_exit_after_a_failed_challenge() {
        assert_eq!(
            phase(vec![snap(1, true, challenge())], &detector(), 200, 200),
            verdict(ChallengeOutcome::Failed, "header", false)
        );
    }

    /// An overridden `resolve` replaces the wait: the window is not spent.
    #[test]
    fn a_hopeless_detector_fails_at_once() {
        let captcha = doc(405, &[("X-Captcha", "1")]);
        let start = Instant::now();
        assert_eq!(
            phase(vec![snap(1, true, captcha)], &hopeless(), 5_000, 5_000),
            verdict(ChallengeOutcome::Failed, "hopeless", true)
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// The first detector in configuration order that flags the page decides.
    #[test]
    fn the_first_matching_detector_decides() {
        let both = doc(403, &[("x-challenge", "challenge"), ("x-captcha", "1")]);
        let mut detectors = detector();
        detectors.extend(hopeless());
        assert_eq!(
            phase(vec![snap(1, true, both.clone())], &detectors, 200, 200),
            verdict(ChallengeOutcome::Failed, "header", false)
        );
        let mut detectors = hopeless();
        detectors.extend(detector());
        assert_eq!(
            phase(vec![snap(1, true, both)], &detectors, 200, 200),
            verdict(ChallengeOutcome::Failed, "hopeless", true)
        );
        assert_eq!(
            HeaderChallengeDetector::new(vec![])
                .with_name("vendor")
                .name(),
            "vendor"
        );
    }

    #[test]
    fn a_request_with_no_verdict_is_classified_by_its_documents() {
        let d = detector();
        let named = |outcome, name: &str| (outcome, Some(name.to_string()));
        // The final document is still a challenge: nobody waited on it.
        assert_eq!(
            classify_challenge(&d, None, &challenge(), Some("header".into())),
            named(ChallengeOutcome::Skipped, "header")
        );
        // A challenge seen earlier was replaced while the strategy ran.
        assert_eq!(
            classify_challenge(&d, None, &doc(200, &[]), Some("header".into())),
            named(ChallengeOutcome::PassedUnwaited, "header")
        );
        assert_eq!(
            classify_challenge(&d, None, &doc(200, &[]), None),
            (ChallengeOutcome::None, None)
        );
    }

    #[test]
    fn a_failed_challenge_that_passed_during_the_strategy_is_passed_late() {
        let d = detector();
        let named = |outcome, name: &str| (outcome, Some(name.to_string()));
        let failed = |exit| verdict(ChallengeOutcome::Failed, "header", exit);
        assert_eq!(
            classify_challenge(&d, failed(false), &doc(200, &[]), Some("header".into())),
            named(ChallengeOutcome::PassedLate, "header")
        );
        // Still a challenge at the end: it did not pass.
        assert_eq!(
            classify_challenge(&d, failed(false), &challenge(), Some("header".into())),
            named(ChallengeOutcome::Failed, "header")
        );
        // An exiting detector returned the challenge page; nothing could pass after it.
        assert_eq!(
            classify_challenge(&d, failed(true), &doc(200, &[]), Some("header".into())),
            named(ChallengeOutcome::Failed, "header")
        );
    }

    #[test]
    fn a_verdict_other_than_a_continued_failure_stands() {
        let d = detector();
        let named = |outcome, name: &str| (outcome, Some(name.to_string()));
        assert_eq!(
            classify_challenge(
                &d,
                verdict(ChallengeOutcome::Passed, "header", false),
                &doc(200, &[]),
                Some("header".into())
            ),
            named(ChallengeOutcome::Passed, "header")
        );
    }
}
