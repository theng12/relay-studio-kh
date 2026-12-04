//! Relay-owned Chrome profile lifecycle.
//!
//! Real Chrome processes, each with its own Relay app-support user-data-dir. Two explicit
//! launch modes exist:
//! - Worker mode (**Open**): Chrome 158 purges CDP-loaded unpacked extensions across restarts
//!   without `--enable-unsafe-extension-debugging`, so worker profiles keep Chrome's control
//!   pipe attached (`--remote-debugging-pipe` + `--enable-unsafe-extension-debugging`) for the
//!   process lifetime to load and seed the bundled unified extension.
//! - Sign-in mode (**Sign in (no flags)**): starts Chrome with zero debugging flags and no
//!   control pipe so Google Sign-In works cleanly without loading Relay extensions.
//! Relay never copies Chrome credentials. Process identity is the pid plus the process start time
//! observed at launch, so a reused pid is never treated as ours.
//!
//! Gateway authentication and worker readback are supplied by the parent-owned manager_gateway
//! module through `ManagerGateway`. Until it is installed every Gateway field is unknown, pacing
//! is a preference, and closing waits instead of stopping Chrome. No endpoint or credential is
//! implemented here.

use crate::manager_gateway;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{Manager, State, WebviewWindow};

const STATE_SCHEMA: u8 = 1;
const RECONCILE_SECONDS: u64 = 15;
const MAX_OPEN_ATTEMPTS: u32 = 3;
const PROFILE_LABEL_LIMIT: usize = 120;
const WORKER_ID_LIMIT: usize = 128;
const IDENTITY_HOLD: &str =
    "Chrome process identity could not be verified; it was not stopped or restarted.";

// ---------------------------------------------------------------------------
// Gateway authority seam (implemented and installed by the parent-owned adapter)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct GatewayProfile {
    pub id: String,
    pub unified_worker_id: Option<String>,
    pub image_worker_id: Option<String>,
    pub video_worker_id: Option<String>,
    pub audio_worker_id: Option<String>,
    /// Exact normalized Gateway origin the worker generations were captured under.
    pub binding_origin: Option<String>,
    pub unified_worker_generation: Option<String>,
    pub image_worker_generation: Option<String>,
    pub video_worker_generation: Option<String>,
}

impl GatewayProfile {
    fn from_stored(profile: &StoredProfile) -> Self {
        Self {
            id: profile.id.clone(),
            unified_worker_id: profile.unified_worker_id.clone(),
            image_worker_id: profile.image_worker_id.clone(),
            video_worker_id: profile.video_worker_id.clone(),
            audio_worker_id: profile.audio_worker_id.clone(),
            binding_origin: profile.binding_origin.clone(),
            unified_worker_generation: profile.unified_worker_generation.clone(),
            image_worker_generation: profile.image_worker_generation.clone(),
            video_worker_generation: profile.video_worker_generation.clone(),
        }
    }
}

/// Authenticated per-profile readback. Missing fields stay unknown in the snapshot.
#[derive(Clone, Default)]
pub(crate) struct GatewayReading {
    pub connection: Option<String>,
    pub connection_state: Option<String>,
    pub sign_in: Option<String>,
    pub readiness: Option<String>,
    pub activity: Option<String>,
    pub provider: Option<String>,
    pub account_id: Option<String>,
    pub observed_at: Option<String>,
    /// Authenticated adapter only. Presence and spend fields are reported at the snapshot root so
    /// the UI never has to dig them out of `credits`; conflicting account rows stay unknown.
    pub credits: Option<serde_json::Value>,
    pub next_eligible_at: Option<String>,
    pub gateway_enabled: Option<bool>,
    pub reserved: Option<f64>,
    pub available: Option<f64>,
    /// Worker/account readings disagree or are stale; the profile needs attention.
    pub attention: bool,
}

#[derive(Clone)]
pub(crate) struct GatewaySupport {
    pub telemetry_authorized: bool,
    pub telemetry_error: Option<String>,
    pub manager_paired: bool,
    pub pacing_applied: bool,
    pub pacing_error: Option<String>,
}

impl GatewaySupport {
    fn unavailable() -> Self {
        Self {
            telemetry_authorized: false,
            telemetry_error: Some("Gateway manager readback is not connected yet.".into()),
            manager_paired: false,
            pacing_applied: false,
            pacing_error: Some(
                "Pacing is saved as a preference until Gateway and the worker acknowledge it."
                    .into(),
            ),
        }
    }
}

/// A close is authorized only by the authenticated adapter, never by a UI caller.
/// Kept for a future Gateway-driven close pause; a local close uses the bounded deadline.
#[allow(dead_code)]
pub(crate) enum CloseAuthorization {
    NotAcknowledged(String),
    Safe,
}

/// Safety is decided inside the authenticated adapter, never by a UI caller.
pub(crate) trait ManagerGateway: Send + Sync {
    /// Cached authenticated readback for the listed profiles. Must return promptly; the adapter
    /// refreshes asynchronously and leaves fields unknown while a read is outstanding.
    fn read(&self, profiles: &[GatewayProfile]) -> HashMap<String, GatewayReading>;
    fn support(
        &self,
        profiles: &[GatewayProfile],
        pacing: &manager_gateway::Pacing,
    ) -> GatewaySupport;
    /// Called while moving a profile to close: issues ONE control for the profile's explicit
    /// image and video workers with `dispatchEnabled: false` and `closeRequested: true`, binds
    /// that attempt to the exact saved origin, kinds and credential generations, and returns
    /// `Safe` only after a fresh paused acknowledgement carrying THIS attempt's revision plus
    /// `safeToClose`. Missing bindings must return `NotAcknowledged`; a cached pre-attempt
    /// acknowledgement is never enough. Must return promptly.
    #[allow(dead_code)]
    fn close_authorization(&self, profile: &GatewayProfile) -> CloseAuthorization;
}

static AUTHORITY: OnceLock<Arc<dyn ManagerGateway>> = OnceLock::new();

/// Parent-owned integration point; no network, token or account code lives here.
#[allow(dead_code)]
pub(crate) fn install_gateway(authority: Arc<dyn ManagerGateway>) -> Result<(), String> {
    AUTHORITY
        .set(authority)
        .map_err(|_| "A Gateway manager authority is already installed.".to_string())
}

fn authority() -> Option<&'static Arc<dyn ManagerGateway>> {
    AUTHORITY.get()
}

#[allow(dead_code)]
fn close_authorization(profile: &GatewayProfile) -> CloseAuthorization {
    match authority() {
        Some(authority) => authority.close_authorization(profile),
        None => CloseAuthorization::NotAcknowledged(
            "Waiting for Gateway's authenticated manager safety readback; no managed Chrome process was stopped."
                .into(),
        ),
    }
}

// ---------------------------------------------------------------------------
// Live adapter: ManagerView -> GatewayReading, cached so the UI never blocks
// ---------------------------------------------------------------------------

struct LiveGateway {
    app: tauri::AppHandle,
    cache: Arc<Mutex<GatewayCache>>,
    pacing_update: tauri::async_runtime::Mutex<()>,
}

#[derive(Default)]
struct GatewayCache {
    /// Origin this cached view was fetched for. A view is never shown or used for close
    /// authorization under a different saved origin.
    origin: Option<String>,
    view: Option<manager_gateway::ManagerView>,
    error: Option<String>,
    pacing_error: Option<String>,
    refreshing: bool,
    last_view: Option<Instant>,
    closes: HashMap<String, CloseState>,
    next_attempt: u64,
}

#[derive(Default)]
struct CloseState {
    in_flight: bool,
    last_attempt: Option<Instant>,
    /// Only an attempt's own response may authorize this profile's close. A cached view from
    /// before the attempt is never enough.
    attempt: Option<CloseAttempt>,
    failure: Option<String>,
}

/// One close control sent for the exact origin and worker bindings saved at that moment.
struct CloseAttempt {
    id: u64,
    origin: String,
    bindings: Vec<manager_gateway::ExpectedWorkerBinding>,
    /// Revision each worker was issued in THIS control response.
    revisions: HashMap<String, String>,
    response_received_at: Option<f64>,
}

impl GatewayCache {
    /// Returns the cached view only for the origin it was fetched from. Changing the saved
    /// origin invalidates the view, error and close bookkeeping before anything can use them.
    fn view_for(&mut self, origin: Option<&str>) -> Option<manager_gateway::ManagerView> {
        if origin.is_none() || self.origin.as_deref() != origin {
            self.origin = origin.map(ToString::to_string);
            self.view = None;
            self.error = None;
            self.pacing_error = None;
            self.last_view = None;
            self.closes.clear();
            return None;
        }
        self.view.clone()
    }

    /// Delayed or equally dated replies cannot replace a newer control snapshot.
    fn publish_view(&mut self, view: manager_gateway::ManagerView) -> bool {
        if !view.received_at.is_finite()
            || view.received_at <= 0.0
            || self
                .view
                .as_ref()
                .is_some_and(|current| view.received_at <= current.received_at)
        {
            return false;
        }
        self.view = Some(view);
        self.error = None;
        self.last_view = Some(Instant::now());
        true
    }
}

impl LiveGateway {
    fn new(app: tauri::AppHandle) -> Self {
        Self {
            app,
            cache: Arc::new(Mutex::new(GatewayCache::default())),
            pacing_update: tauri::async_runtime::Mutex::new(()),
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, GatewayCache> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn refresh(&self) {
        let origin = gateway_origin(&self.app);
        let mut cache = self.cache();
        // Validate against the saved origin before anything else can consume the cache.
        let _ = cache.view_for(origin.as_deref());
        if cache.refreshing {
            return;
        }
        let Some(origin) = origin else {
            cache.error = Some("Save a Gateway address first.".into());
            return;
        };
        cache.refreshing = true;
        drop(cache);
        let shared_cache = self.cache.clone();
        let _ = tauri::async_runtime::spawn(async move {
            let result = manager_gateway::read(&origin).await;
            let mut cache = shared_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.refreshing = false;
            // A view fetched for an older origin is discarded, never displayed.
            if cache.origin.as_deref() != Some(origin.as_str()) {
                return;
            }
            match result {
                Ok(view) => {
                    cache.publish_view(view);
                }
                Err(error) => cache.error = Some(error.to_string()),
            }
        });
    }

    fn remember(&self, origin: String, view: manager_gateway::ManagerView) {
        let mut cache = self.cache();
        let _ = cache.view_for(Some(origin.as_str()));
        cache.publish_view(view);
        cache.closes.clear();
    }

    fn forget(&self) {
        let mut cache = self.cache();
        cache.origin = None;
        cache.view = None;
        cache.error = None;
        cache.pacing_error = None;
        cache.last_view = None;
        cache.closes.clear();
    }

    /// Cached authenticated readback with the origin it belongs to, for deliberate Save.
    fn current_view(&self) -> Option<(String, manager_gateway::ManagerView)> {
        let origin = gateway_origin(&self.app)?;
        let mut cache = self.cache();
        let view = cache.view_for(Some(origin.as_str()))?;
        Some((origin, view))
    }

    async fn apply_saved_pacing(&self, shared: &Shared) {
        // Serialize writes and read the latest persisted preference after taking the lock.
        let _serial = self.pacing_update.lock().await;
        let origin = gateway_origin(&self.app);
        let result: Result<manager_gateway::ManagerView, String> = async {
            let origin = origin.as_deref().ok_or("Save a Gateway address first.")?;
            let (profiles, pacing) = {
                let inner = locked(shared)?;
                let stored = stored_or_error(&inner)?;
                (gateway_profiles(stored), saved_pacing(&stored.settings))
            };
            let (view_origin, view) = self
                .current_view()
                .ok_or("Read Gateway before applying pacing.")?;
            if view_origin != origin {
                return Err("Gateway address changed before pacing could be sent.".into());
            }
            let ids = pacing_worker_ids(&view, &profiles, origin, epoch_now())?;
            manager_gateway::set_pacing(origin, &ids, pacing)
                .await
                .map_err(|error| error.to_string())
        }
        .await;
        let mut cache = self.cache();
        if gateway_origin(&self.app) != origin || cache.origin != origin {
            return;
        }
        match result {
            Ok(view) => {
                cache.publish_view(view);
                cache.pacing_error = None;
            }
            Err(error) => {
                cache.pacing_error = Some(format!(
                    "Pacing preference saved; Gateway update failed: {error}"
                ))
            }
        }
    }
}

impl ManagerGateway for LiveGateway {
    fn read(&self, profiles: &[GatewayProfile]) -> HashMap<String, GatewayReading> {
        let origin = gateway_origin(&self.app);
        let stale = {
            let cache = self.cache();
            cache.origin.as_deref() != origin.as_deref()
                || cache.view.is_none()
                || cache
                    .last_view
                    .map_or(true, |at| at.elapsed() >= Duration::from_secs(5))
        };
        if stale {
            self.refresh();
        }
        let view = self.cache().view_for(origin.as_deref());
        let Some(view) = view else {
            return HashMap::new();
        };
        profiles
            .iter()
            .map(|profile| (profile.id.clone(), reading_for(&view, profile)))
            .collect()
    }

    fn support(
        &self,
        profiles: &[GatewayProfile],
        pacing: &manager_gateway::Pacing,
    ) -> GatewaySupport {
        let origin = gateway_origin(&self.app);
        let manager_paired = origin
            .as_deref()
            .is_some_and(|origin| manager_gateway::paired(origin).unwrap_or(false));
        let mut cache = self.cache();
        let view = cache.view_for(origin.as_deref());
        let fresh = view.as_ref().is_some_and(|view| view.is_fresh(epoch_now()));
        let authorized = view.is_some();
        let mut telemetry_error = cache.error.clone();
        if telemetry_error.is_none() && authorized && !fresh {
            telemetry_error = Some("Gateway manager readback is stale.".into());
        }
        if telemetry_error.is_none() && !authorized {
            telemetry_error = Some("Waiting for the first Gateway manager readback.".into());
        }
        let pacing_applied = view.as_ref().is_some_and(|view| {
            origin.as_deref().is_some_and(|origin| {
                pacing_is_applied(view, profiles, origin, pacing, epoch_now())
            })
        });
        GatewaySupport {
            telemetry_authorized: authorized,
            telemetry_error,
            manager_paired,
            pacing_applied,
            pacing_error: (!pacing_applied).then(|| {
                cache.pacing_error.clone().unwrap_or_else(|| {
                    "Pacing is saved; waiting for every bound worker to acknowledge the current revision and range. Save again to retry a failed update."
                        .to_string()
                })
            }),
        }
    }

    #[allow(dead_code)]
    fn close_authorization(&self, profile: &GatewayProfile) -> CloseAuthorization {
        let Some(origin) = gateway_origin(&self.app) else {
            return CloseAuthorization::NotAcknowledged("Save a Gateway address first.".into());
        };
        // Only workers that exist are asked about; unbound profiles never reach this path.
        let expected = match close_bindings(profile, &origin) {
            Ok(bindings) => bindings,
            Err(reason) => return CloseAuthorization::NotAcknowledged(reason),
        };
        let mut cache = self.cache();
        // A view from another origin can never authorize stopping this profile's Chrome.
        let view = cache.view_for(Some(origin.as_str()));
        // Reserve this attempt's identity before the per-profile entry borrow exists.
        cache.next_attempt = cache.next_attempt.saturating_add(1);
        let attempt_id = cache.next_attempt;
        let state = cache.closes.entry(profile.id.clone()).or_default();
        // An origin or binding change makes an earlier attempt unusable, including one still in
        // flight: its response must not publish a view or mark a later attempt complete.
        if state
            .attempt
            .as_ref()
            .is_some_and(|attempt| !attempt_is_current(attempt, &origin, &expected))
        {
            state.attempt = None;
            state.failure = None;
        }
        if let Some(attempt) = state.attempt.take() {
            if attempt.revisions.is_empty() {
                state.attempt = Some(attempt);
                return CloseAuthorization::NotAcknowledged(
                    "Waiting for this close attempt's authenticated control response.".into(),
                );
            }
            let Some(view) = view.as_ref() else {
                state.attempt = Some(attempt);
                return CloseAuthorization::NotAcknowledged(
                    "Waiting for this close attempt's fresh authenticated readback.".into(),
                );
            };
            if let Some(reason) = attempt_revision_mismatch(view, &attempt) {
                // A fresh view without this attempt's revision means a later authorized
                // control replaced it. Drop the attempt; the rate limit spaces the next one.
                state.failure = Some(reason);
            } else {
                let safety = manager_gateway::close_safety_for_bindings(view, &expected);
                if safety.safe_to_close {
                    // Keep the completed attempt until reconcile observes the close finish.
                    state.attempt = Some(attempt);
                    return CloseAuthorization::Safe;
                }
                let reason = close_reason(&safety);
                state.attempt = Some(attempt);
                return CloseAuthorization::NotAcknowledged(reason);
            }
        }
        let waiting = state.failure.clone().unwrap_or_else(|| {
            "Waiting for a generation-bound close attempt for this profile.".into()
        });
        if state.in_flight
            || state
                .last_attempt
                .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return CloseAuthorization::NotAcknowledged(waiting);
        }
        let ids: Vec<String> = expected
            .iter()
            .map(|binding| binding.worker_id.clone())
            .collect();
        state.attempt = Some(CloseAttempt {
            id: attempt_id,
            origin: origin.clone(),
            bindings: expected.clone(),
            revisions: HashMap::new(),
            response_received_at: None,
        });
        state.failure = None;
        state.in_flight = true;
        state.last_attempt = Some(Instant::now());
        drop(cache);
        let shared_cache = self.cache.clone();
        let profile_id = profile.id.clone();
        let _ = tauri::async_runtime::spawn(async move {
            let result = manager_gateway::control(&origin, &ids, false, Some(true), None).await;
            let mut cache = shared_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let cache = &mut *cache;
            // Only this attempt's origin and identity may publish a result.
            if cache.origin.as_deref() != Some(origin.as_str()) {
                return;
            }
            let current_id = cache
                .closes
                .get(&profile_id)
                .and_then(|state| state.attempt.as_ref())
                .map(|attempt| attempt.id);
            if current_id != Some(attempt_id) {
                return;
            }
            match result {
                Ok(view) => {
                    let bindings = cache
                        .closes
                        .get(&profile_id)
                        .and_then(|state| state.attempt.as_ref())
                        .map(|attempt| attempt.bindings.clone())
                        .unwrap_or_default();
                    let revisions = response_revisions(&view, &bindings);
                    let response_received_at = view.received_at;
                    if !cache.publish_view(view) {
                        if let Some(state) = cache.closes.get_mut(&profile_id) {
                            state.in_flight = false;
                            state.attempt = None;
                            state.failure = Some(
                                "A newer or equally dated Gateway view is already cached; this delayed close response cannot authorize close.".into(),
                            );
                        }
                        return;
                    }
                    if let Some(state) = cache.closes.get_mut(&profile_id) {
                        state.in_flight = false;
                        match revisions {
                            Ok(revisions) => {
                                if let Some(attempt) = state.attempt.as_mut() {
                                    attempt.revisions = revisions;
                                    attempt.response_received_at = Some(response_received_at);
                                }
                                state.failure = None;
                            }
                            Err(reason) => {
                                state.attempt = None;
                                state.failure = Some(reason);
                            }
                        }
                    }
                }
                Err(error) => {
                    if let Some(state) = cache.closes.get_mut(&profile_id) {
                        state.in_flight = false;
                        state.attempt = None;
                        state.failure = Some(format!(
                            "Gateway did not accept the close control; close waits. {error}"
                        ));
                    }
                }
            }
        });
        CloseAuthorization::NotAcknowledged(
            "Requested one generation-bound pause for this close; waiting for this attempt's fresh paused acknowledgement and safe-to-close readback."
                .into(),
        )
    }
}

fn gateway_origin(app: &tauri::AppHandle) -> Option<String> {
    super::current(app)
        .ok()
        .and_then(|settings| settings.gateway_url)
}

/// Pairing uses the saved, already-normalized Gateway origin; the caller never supplies one.
fn required_origin(origin: Option<String>) -> Result<String, String> {
    origin.ok_or_else(|| "Save a Gateway address first.".to_string())
}

fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn kind_matches(actual: Option<&str>, expected: &str) -> bool {
    actual == Some(expected) || (expected == "all" && actual == Some("unified"))
}

fn worker_ids(profile: &GatewayProfile) -> Vec<String> {
    let mut ids = Vec::new();
    for id in [
        profile.unified_worker_id.clone(),
        profile.image_worker_id.clone(),
        profile.video_worker_id.clone(),
    ]
    .into_iter()
    .flatten()
    {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !ids.iter().any(|existing| existing == trimmed) {
            ids.push(trimmed.to_string());
        }
    }
    ids
}

#[allow(dead_code)]
fn close_reason(safety: &manager_gateway::CloseSafety) -> String {
    if let Some(reason) = &safety.reason {
        return reason.clone();
    }
    if safety.waiting_on.is_empty() {
        "Waiting for Gateway's safe-to-close readback.".into()
    } else {
        format!(
            "Waiting for Gateway safety: {}.",
            safety.waiting_on.join(", ")
        )
    }
}

fn saved_pacing(settings: &StoredSettings) -> manager_gateway::Pacing {
    manager_gateway::Pacing {
        min_seconds: settings.pause_min_seconds,
        max_seconds: settings.pause_max_seconds,
    }
}

fn gateway_profiles(stored: &Stored) -> Vec<GatewayProfile> {
    stored
        .profiles
        .iter()
        .map(GatewayProfile::from_stored)
        .collect()
}

fn pacing_worker_ids(
    view: &manager_gateway::ManagerView,
    profiles: &[GatewayProfile],
    origin: &str,
    now: f64,
) -> Result<Vec<String>, String> {
    if !view.is_fresh(now) {
        return Err("Gateway readback is stale; pacing was not sent.".into());
    }
    let mut ids = Vec::new();
    for profile in profiles
        .iter()
        .filter(|profile| !worker_ids(profile).is_empty())
    {
        let bindings = expected_bindings(profile, origin)?;
        for binding in bindings {
            let worker = view
                .workers
                .iter()
                .find(|worker| worker.worker_id == binding.worker_id)
                .ok_or("A bound worker is outside the current manager readback.")?;
            if !worker.has_live_token
                || !kind_matches(worker.kind.as_deref(), &binding.kind)
                || worker.control.credential_generation.as_deref()
                    != Some(binding.credential_generation.as_str())
            {
                return Err(
                    "A worker binding changed; save the account binding before applying pacing."
                        .into(),
                );
            }
            if ids.contains(&binding.worker_id) {
                return Err("A worker is assigned to more than one saved profile.".into());
            }
            ids.push(binding.worker_id);
        }
    }
    if ids.is_empty() {
        return Err("Bind a unified worker or image and video workers before applying pacing.".into());
    }
    Ok(ids)
}

fn pacing_is_applied(
    view: &manager_gateway::ManagerView,
    profiles: &[GatewayProfile],
    origin: &str,
    pacing: &manager_gateway::Pacing,
    now: f64,
) -> bool {
    let Ok(ids) = pacing_worker_ids(view, profiles, origin, now) else {
        return false;
    };
    ids.iter().all(|id| {
        let Some(worker) = view.workers.iter().find(|worker| &worker.worker_id == id) else {
            return false;
        };
        let Some(state) = &worker.state else {
            return false;
        };
        let matches = |actual: Option<&manager_gateway::Pacing>| {
            actual.is_some_and(|actual| {
                actual.min_seconds == pacing.min_seconds && actual.max_seconds == pacing.max_seconds
            })
        };
        worker.fresh
            && worker.received_at.is_some_and(|at| {
                at.is_finite() && at > 0.0 && at <= now && now - at <= view.max_age_seconds
            })
            && state.observed_at.is_some_and(|at| {
                at.is_finite() && at > 0.0 && at <= now && now - at <= view.max_age_seconds
            })
            && worker.control.revision.as_deref().is_some_and(|revision| {
                !revision.is_empty() && state.control_revision.as_deref() == Some(revision)
            })
            && matches(worker.control.pacing.as_ref())
            && matches(state.pacing.as_ref())
    })
}

/// Either a unified worker or both physical siblings must be explicitly bound with the exact
/// generation captured for this origin.
fn expected_bindings(
    profile: &GatewayProfile,
    origin: &str,
) -> Result<Vec<manager_gateway::ExpectedWorkerBinding>, String> {
    let unified = profile
        .unified_worker_id
        .as_deref()
        .filter(|id| !id.is_empty());
    let image = profile
        .image_worker_id
        .as_deref()
        .filter(|id| !id.is_empty());
    let video = profile
        .video_worker_id
        .as_deref()
        .filter(|id| !id.is_empty());
    if unified.is_none() {
        let (Some(image), Some(video)) = (image, video) else {
            return Err(
                "Both an image and a video worker (or a unified worker) must be bound before this profile can close."
                    .into(),
            );
        };
        if image == video {
            return Err(
                "The image and video bindings must be two different workers; close waits.".into(),
            );
        }
    } else if (image.is_some() && image == video)
        || (image.is_some() && image == unified)
        || (video.is_some() && video == unified)
    {
        return Err(
            "Worker bindings on a single profile must be distinct workers; close waits.".into(),
        );
    }
    let Some(binding_origin) = profile.binding_origin.as_deref() else {
        return Err(
            "This profile has no saved Gateway worker binding; save the account binding while Gateway is connected."
                .into(),
        );
    };
    if binding_origin != origin {
        return Err(
            "This profile's worker binding belongs to a different Gateway address; save the account binding again."
                .into(),
        );
    }
    let mut bindings = Vec::new();
    if let Some(unified) = unified {
        let Some(unified_generation) = profile
            .unified_worker_generation
            .as_deref()
            .filter(|generation| !generation.is_empty())
        else {
            return Err(
                "The saved credential generation for this unified worker is unknown; save the account binding while Gateway is connected."
                    .into(),
            );
        };
        bindings.push(manager_gateway::ExpectedWorkerBinding {
            worker_id: unified.to_string(),
            kind: "all".into(),
            credential_generation: unified_generation.to_string(),
        });
    }
    if let Some(image) = image {
        let Some(image_generation) = profile
            .image_worker_generation
            .as_deref()
            .filter(|generation| !generation.is_empty())
        else {
            return Err(
                "The saved credential generation for an image or video worker is unknown; save the account binding while Gateway is connected."
                    .into(),
            );
        };
        bindings.push(manager_gateway::ExpectedWorkerBinding {
            worker_id: image.to_string(),
            kind: "image".into(),
            credential_generation: image_generation.to_string(),
        });
    }
    if let Some(video) = video {
        let Some(video_generation) = profile
            .video_worker_generation
            .as_deref()
            .filter(|generation| !generation.is_empty())
        else {
            return Err(
                "The saved credential generation for an image or video worker is unknown; save the account binding while Gateway is connected."
                    .into(),
            );
        };
        bindings.push(manager_gateway::ExpectedWorkerBinding {
            worker_id: video.to_string(),
            kind: "video".into(),
            credential_generation: video_generation.to_string(),
        });
    }
    Ok(bindings)
}

/// A profile with no worker ids is local work: Relay stops its own Chrome without Gateway.
fn no_close_workers(profile: &GatewayProfile) -> bool {
    [
        &profile.unified_worker_id,
        &profile.image_worker_id,
        &profile.video_worker_id,
    ]
    .iter()
    .all(|id| id.as_deref().map_or(true, str::is_empty))
}

/// Graceful close asks Gateway only about the worker kinds this profile actually has.
fn close_bindings(
    profile: &GatewayProfile,
    origin: &str,
) -> Result<Vec<manager_gateway::ExpectedWorkerBinding>, String> {
    let mut bindings = Vec::new();
    for (id, generation, kind) in [
        (
            &profile.unified_worker_id,
            &profile.unified_worker_generation,
            "all",
        ),
        (
            &profile.image_worker_id,
            &profile.image_worker_generation,
            "image",
        ),
        (
            &profile.video_worker_id,
            &profile.video_worker_generation,
            "video",
        ),
    ] {
        let Some(id) = id.as_deref().filter(|id| !id.is_empty()) else {
            continue;
        };
        let Some(binding_origin) = profile.binding_origin.as_deref() else {
            return Err(
                "This profile has no saved Gateway worker binding; save the account binding while Gateway is connected."
                    .into(),
            );
        };
        if binding_origin != origin {
            return Err(
                "This profile's worker binding belongs to a different Gateway address; save the account binding again."
                    .into(),
            );
        }
        let Some(generation) = generation.as_deref().filter(|value| !value.is_empty()) else {
            return Err(
                "The saved credential generation for this worker is unknown; save the account binding while Gateway is connected."
                    .into(),
            );
        };
        if bindings
            .iter()
            .any(|binding: &manager_gateway::ExpectedWorkerBinding| binding.worker_id == id)
        {
            return Err(
                "The image and video bindings must be two different workers; close waits.".into(),
            );
        }
        bindings.push(manager_gateway::ExpectedWorkerBinding {
            worker_id: id.to_string(),
            kind: kind.into(),
            credential_generation: generation.to_string(),
        });
    }
    if bindings.is_empty() {
        return Err("This profile has no Gateway worker to stop.".into());
    }
    Ok(bindings)
}

fn same_bindings(
    left: &[manager_gateway::ExpectedWorkerBinding],
    right: &[manager_gateway::ExpectedWorkerBinding],
) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.worker_id == right.worker_id
                && left.kind == right.kind
                && left.credential_generation == right.credential_generation
        })
}

fn attempt_is_current(
    attempt: &CloseAttempt,
    origin: &str,
    expected: &[manager_gateway::ExpectedWorkerBinding],
) -> bool {
    attempt.origin == origin && same_bindings(&attempt.bindings, expected)
}

/// The revision a worker currently reports must be the one issued to it by THIS close attempt's
/// response. A later control's revision is not inherited.
fn attempt_revision_mismatch(
    view: &manager_gateway::ManagerView,
    attempt: &CloseAttempt,
) -> Option<String> {
    if !attempt.response_received_at.is_some_and(|received_at| {
        received_at.is_finite()
            && received_at > 0.0
            && view.received_at.is_finite()
            && view.received_at >= received_at
    }) {
        return Some("Waiting for readback at or after this close attempt's response.".into());
    }
    for binding in &attempt.bindings {
        let Some(expected) = attempt.revisions.get(&binding.worker_id) else {
            return Some("Waiting for this close attempt's authenticated revision.".into());
        };
        let Some(worker) = view
            .workers
            .iter()
            .find(|worker| worker.worker_id == binding.worker_id)
        else {
            return Some(format!(
                "Worker {} is absent from the fresh readback; close waits.",
                binding.worker_id
            ));
        };
        if worker.control.revision.as_deref() != Some(expected.as_str()) {
            return Some(format!(
                "Worker {} reports a different control revision than this close attempt issued; close waits.",
                binding.worker_id
            ));
        }
    }
    None
}

/// A control response is usable only when every bound worker is present, live, still the expected
/// kind and generation, has close applied, and carries the revision this attempt issued.
fn response_revisions(
    view: &manager_gateway::ManagerView,
    bindings: &[manager_gateway::ExpectedWorkerBinding],
) -> Result<HashMap<String, String>, String> {
    let mut revisions = HashMap::new();
    for binding in bindings {
        let Some(worker) = view
            .workers
            .iter()
            .find(|worker| worker.worker_id == binding.worker_id)
        else {
            return Err(format!(
                "Gateway's close response omitted worker {}; close waits.",
                binding.worker_id
            ));
        };
        if !worker.has_live_token {
            return Err(format!(
                "Worker {} has no live credential; close waits.",
                binding.worker_id
            ));
        }
        if !kind_matches(worker.kind.as_deref(), &binding.kind) {
            return Err(format!(
                "Worker {} no longer matches its saved kind; close waits.",
                binding.worker_id
            ));
        }
        if worker.control.credential_generation.as_deref()
            != Some(binding.credential_generation.as_str())
        {
            return Err(format!(
                "Worker {} credential generation changed; reconcile the account binding.",
                binding.worker_id
            ));
        }
        if worker.control.dispatch_enabled || worker.control.close_requested != Some(true) {
            return Err(format!(
                "Gateway did not apply dispatch off and close for worker {}; close waits.",
                binding.worker_id
            ));
        }
        let revision = worker
            .control
            .revision
            .as_deref()
            .filter(|revision| !revision.is_empty())
            .ok_or_else(|| {
                format!(
                    "Gateway's close response has no revision for worker {}; close waits.",
                    binding.worker_id
                )
            })?;
        revisions.insert(binding.worker_id.clone(), revision.to_string());
    }
    Ok(revisions)
}

/// Deliberate pairing or Save captures generations only from a fresh authenticated response that
/// shows each bound kind live, of the matching kind, with a nonempty generation. An account that
/// binds only one kind verifies only that kind; a bound kind that cannot be verified fails the
/// whole capture rather than quietly weakening close safety for it.
fn verified_generations(
    view: &manager_gateway::ManagerView,
    unified_worker_id: Option<&str>,
    image_worker_id: Option<&str>,
    video_worker_id: Option<&str>,
    now: f64,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    if !view.is_fresh(now) {
        return None;
    }
    let generation = |id: &str, kind: &str| {
        let worker = view.workers.iter().find(|worker| worker.worker_id == id)?;
        if !worker.has_live_token || !kind_matches(worker.kind.as_deref(), kind) {
            return None;
        }
        let received_at = worker.received_at?;
        if !worker.fresh
            || !received_at.is_finite()
            || received_at <= 0.0
            || received_at > now + 5.0
            || now - received_at > view.max_age_seconds
        {
            return None;
        }
        worker
            .control
            .credential_generation
            .as_deref()
            .filter(|generation| !generation.is_empty())
            .map(ToString::to_string)
    };
    let unified = match unified_worker_id.filter(|id| !id.is_empty()) {
        Some(id) => Some(generation(id, "all")?),
        None => None,
    };
    let image = match image_worker_id.filter(|id| !id.is_empty()) {
        Some(id) => Some(generation(id, "image")?),
        None => None,
    };
    let video = match video_worker_id.filter(|id| !id.is_empty()) {
        Some(id) => Some(generation(id, "video")?),
        None => None,
    };
    if unified.is_none() && image.is_none() && video.is_none() {
        return None;
    }
    Some((unified, image, video))
}

fn complete_binding(profile: &StoredProfile) -> bool {
    profile.binding_origin.is_some()
        && (profile.unified_worker_id.as_deref().is_none_or(str::is_empty)
            || profile.unified_worker_generation.is_some())
        && (profile.image_worker_id.as_deref().is_none_or(str::is_empty)
            || profile.image_worker_generation.is_some())
        && (profile.video_worker_id.as_deref().is_none_or(str::is_empty)
            || profile.video_worker_generation.is_some())
}

/// Pairing is a reconciliation point only for a missing initial binding. A recorded binding,
/// including a generation a newer response disagrees with, is left for an explicit account Save.
fn fill_initial_bindings(
    stored: &mut Stored,
    origin: &str,
    view: &manager_gateway::ManagerView,
    now: f64,
) {
    for profile in &mut stored.profiles {
        if complete_binding(profile) {
            continue;
        }
        let Some((unified, image, video)) = verified_generations(
            view,
            profile.unified_worker_id.as_deref(),
            profile.image_worker_id.as_deref(),
            profile.video_worker_id.as_deref(),
            now,
        ) else {
            continue;
        };
        profile.unified_worker_generation = unified;
        profile.image_worker_generation = image;
        profile.video_worker_generation = video;
        profile.binding_origin = Some(origin.to_string());
    }
}

fn bind_after_pair(
    shared: &Shared,
    origin: &str,
    view: &manager_gateway::ManagerView,
) -> Result<(), String> {
    mutate(shared, |stored| {
        fill_initial_bindings(stored, origin, view, epoch_now());
        Ok(())
    })
}

/// Worker state is current only while its telemetry is fresh and inside the view's age limit.
fn live_state<'a>(
    view: &'a manager_gateway::ManagerView,
    id: &str,
    now: f64,
) -> Option<&'a manager_gateway::WorkerState> {
    let worker = view.workers.iter().find(|worker| worker.worker_id == id)?;
    if !worker.fresh {
        return None;
    }
    let received_at = worker.received_at?;
    if !received_at.is_finite() || received_at <= 0.0 || now - received_at > view.max_age_seconds {
        return None;
    }
    worker.state.as_ref()
}

/// Every bound worker must report the same value; missing, stale or differing readings stay unknown.
fn agreed_state(
    states: &[Option<&manager_gateway::WorkerState>],
    field: fn(&manager_gateway::WorkerState) -> Option<String>,
) -> Option<String> {
    let values: Option<Vec<String>> = states
        .iter()
        .map(|state| (*state).and_then(|state| field(state)))
        .collect();
    let values = values?;
    let first = values.first()?.clone();
    values.iter().all(|value| *value == first).then_some(first)
}

fn latest_observed(states: &[Option<&manager_gateway::WorkerState>]) -> Option<String> {
    let values: Option<Vec<f64>> = states
        .iter()
        .map(|state| (*state).and_then(|state| state.observed_at))
        .collect();
    values?
        .into_iter()
        .reduce(f64::max)
        .map(|value| value.to_string())
}

fn reading_for(view: &manager_gateway::ManagerView, profile: &GatewayProfile) -> GatewayReading {
    reading_for_at(view, profile, epoch_now())
}

fn reading_for_at(
    view: &manager_gateway::ManagerView,
    profile: &GatewayProfile,
    now: f64,
) -> GatewayReading {
    let ids = worker_ids(profile);
    // A stale view or an unbound profile is fully unknown, never last-known state shown as now.
    if ids.is_empty() || !view.is_fresh(now) {
        return GatewayReading::default();
    }
    let states: Vec<Option<&manager_gateway::WorkerState>> =
        ids.iter().map(|id| live_state(view, id, now)).collect();
    let rows: Vec<&manager_gateway::ManagerAccount> = view
        .accounts
        .iter()
        .filter(|account| account.workers.iter().any(|id| ids.contains(id)))
        .collect();
    // Two different accounts on one physical profile must not share credits as if they matched.
    let mismatched = rows.first().is_some_and(|first| {
        rows.iter()
            .any(|row| row.provider != first.provider || row.account_id != first.account_id)
    });
    let account = rows.first().copied().filter(|_| !mismatched);
    // G1 reports one word per worker; agreement across bound kinds is the profile's label.
    let connection_state = {
        let mut values: Vec<String> = ids
            .iter()
            .filter_map(|id| {
                view.workers
                    .iter()
                    .find(|worker| &worker.worker_id == id && worker.fresh)
                    .and_then(|worker| worker.connection_state.clone())
            })
            .collect();
        values.sort();
        values.dedup();
        (values.len() == 1).then(|| values.remove(0))
    };
    GatewayReading {
        connection: agreed_state(&states, |state| state.connection.clone()),
        connection_state,
        sign_in: agreed_state(&states, |state| state.sign_in.clone()),
        readiness: agreed_state(&states, |state| state.readiness.clone()),
        activity: agreed_state(&states, |state| state.activity.clone()),
        provider: account.map(|account| account.provider.clone()),
        account_id: account.map(|account| account.account_id.clone()),
        observed_at: latest_observed(&states),
        credits: account
            .filter(|account| account.balance.is_some() || account.credit_buckets.is_some())
            .map(|account| {
                serde_json::json!({
                    "balance": account.balance.clone(),
                    "fresh": account.fresh,
                    "reset_at": account.reset_at,
                    "credit_buckets": account.credit_buckets.clone(),
                    "gateway_enabled": account.gateway_enabled,
                    "reserved": account.reserved,
                    "available": account.available,
                })
            }),
        next_eligible_at: agreed_state(&states, |state| {
            state.next_eligible_at.map(|value| value.to_string())
        }),
        gateway_enabled: account.map(|account| account.gateway_enabled),
        reserved: account.and_then(|account| account.reserved),
        available: account.and_then(|account| account.available),
        attention: mismatched
            || states
                .iter()
                .any(|state| (*state).and_then(|state| state.attention).unwrap_or(false)),
    }
}

// ---------------------------------------------------------------------------
// Persisted state
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
struct StoredProfile {
    id: String,
    number: u32,
    label: String,
    enabled: bool,
    desired_open: bool,
    image_worker_id: Option<String>,
    video_worker_id: Option<String>,
    #[serde(default)]
    audio_worker_id: Option<String>,
    #[serde(default)]
    unified_worker_id: Option<String>,
    /// Exact normalized Gateway origin and per-worker credential generations captured by a
    /// deliberate pairing or explicit account Save. Label-only saves never change them.
    #[serde(default)]
    binding_origin: Option<String>,
    #[serde(default)]
    unified_worker_generation: Option<String>,
    #[serde(default)]
    image_worker_generation: Option<String>,
    #[serde(default)]
    video_worker_generation: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    pid_started: Option<String>,
    #[serde(default)]
    binary: Option<String>,
    #[serde(default)]
    close_pending: bool,
    /// Epoch seconds when this close was requested; shown while `close_pending` is set.
    #[serde(default)]
    close_requested_at: Option<f64>,
    #[serde(default)]
    open_failures: u32,
    /// Fingerprint of the extension folders, Gateway origin and seed this profile was last
    /// prepared with. A browsing launch is ordinary Chrome; preparation happens only when this
    /// no longer matches what Relay would install and seed today.
    #[serde(default)]
    prepared: Option<String>,
    /// Chrome's registry for this profile as it was at preparation. Kept so the setup page stays
    /// preparation-time truth after a Relay restart, without a live read.
    #[serde(default)]
    prepared_extensions: Vec<LoadedExtension>,
    /// True once the user has opened this profile cleanly in Sign-in mode (no debugging flags).
    /// Guides the UI to show "Sign in (no flags)" as the primary action on fresh profiles.
    #[serde(default)]
    signin_opened: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredSettings {
    #[serde(default)]
    memory_budget_mb: Option<u64>,
    #[serde(default = "default_reserve_mb")]
    reserve_mb: u64,
    #[serde(default)]
    max_active: Option<u32>,
    #[serde(default = "default_pause_min_seconds")]
    pause_min_seconds: f64,
    #[serde(default = "default_pause_max_seconds")]
    pause_max_seconds: f64,
    /// Last measured memory cost of one open account. Persisted so the number survives the process
    /// and can be explained later; the probe still governs, this only remembers what it saw.
    #[serde(default)]
    measured_per_profile_mb: Option<u64>,
}

fn default_reserve_mb() -> u64 {
    2048
}
fn default_pause_min_seconds() -> f64 {
    5.0
}
fn default_pause_max_seconds() -> f64 {
    15.0
}

impl Default for StoredSettings {
    fn default() -> Self {
        Self {
            memory_budget_mb: None,
            reserve_mb: default_reserve_mb(),
            max_active: None,
            pause_min_seconds: default_pause_min_seconds(),
            pause_max_seconds: default_pause_max_seconds(),
            measured_per_profile_mb: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Stored {
    #[serde(default = "default_schema")]
    schema: u8,
    #[serde(default = "default_next_number")]
    next_number: u32,
    #[serde(default)]
    profiles: Vec<StoredProfile>,
    #[serde(default)]
    settings: StoredSettings,
    // The account admitted in the last pass, kept on disk so a restart (including an update
    // restart) continues the rotation instead of starting at the head of the list again.
    #[serde(default)]
    last_admitted: Option<u32>,
}

fn default_schema() -> u8 {
    STATE_SCHEMA
}
fn default_next_number() -> u32 {
    1
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            schema: STATE_SCHEMA,
            next_number: 1,
            profiles: Vec::new(),
            settings: StoredSettings::default(),
            last_admitted: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Snapshot (exact crossing names are emitted as snake_case fields)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub(crate) struct Snapshot {
    profiles: Vec<ProfileSnapshot>,
    memory: MemorySnapshot,
    settings: SettingsSnapshot,
    support: SupportSnapshot,
}

#[derive(Serialize)]
struct ProfileSnapshot {
    id: String,
    number: u32,
    label: String,
    enabled: bool,
    desired_open: bool,
    process_state: &'static str,
    process_id: Option<u32>,
    memory_mb: Option<u64>,
    close_pending: bool,
    close_requested_at: Option<f64>,
    error: Option<String>,
    attention: bool,
    signin_mode: bool,
    signin_opened: bool,
    seeding: Option<String>,
    gateway: GatewaySnapshot,
}

#[derive(Serialize)]
struct GatewaySnapshot {
    connection: String,
    connection_state: Option<String>,
    sign_in: String,
    readiness: String,
    activity: String,
    provider: Option<String>,
    account_id: Option<String>,
    unified_worker_id: Option<String>,
    image_worker_id: Option<String>,
    video_worker_id: Option<String>,
    audio_worker_id: Option<String>,
    observed_at: Option<String>,
    credits: Option<serde_json::Value>,
    next_eligible_at: Option<String>,
    // Reported at the root to match the UI; `credits` may repeat them but they are never summed.
    gateway_enabled: Option<bool>,
    reserved: Option<f64>,
    available: Option<f64>,
}

#[derive(Serialize)]
struct MemorySnapshot {
    physical_mb: Option<u64>,
    available_mb: Option<u64>,
    budget_mb: Option<u64>,
    used_mb: Option<u64>,
    per_profile_mb: Option<u64>,
    queued: u32,
    reason: Option<String>,
}

#[derive(Serialize)]
struct SettingsSnapshot {
    memory_budget_mb: Option<u64>,
    reserve_mb: u64,
    max_active: Option<u32>,
    pause_min_seconds: f64,
    pause_max_seconds: f64,
}

#[derive(Serialize)]
struct SupportSnapshot {
    native: bool,
    chrome_available: bool,
    telemetry_authorized: bool,
    telemetry_error: Option<String>,
    manager_paired: bool,
    pacing_applied: bool,
    pacing_error: Option<String>,
}

// ---------------------------------------------------------------------------
// Native manager
// ---------------------------------------------------------------------------

pub(crate) struct BrowserManager {
    shared: Arc<Shared>,
}

struct Shared {
    app: tauri::AppHandle,
    state_path: PathBuf,
    profiles_dir: PathBuf,
    chrome: Option<PathBuf>,
    gateway: Arc<LiveGateway>,
    inner: Mutex<Inner>,
    // Retained spawn leases: a live Child proves this exact pid is still our process, so its
    // start time may be captured safely and a reused pid is never adopted.
    children: Mutex<HashMap<u32, SpawnLease>>,
    // Chrome's extension registry as registered when each open profile launched.
    prepared: Mutex<HashMap<String, Vec<LoadedExtension>>>,
}

struct SpawnLease {
    child: Child,
    // Session-scoped Chrome control pipe used to load, seed, and keep Relay's unpacked
    // extensions active in Chrome 158; dropping it closes the pipe and Chrome, so the lease owns
    // it for the process lifetime.
    #[allow(dead_code)]
    devtools: Option<super::devtools::Devtools>,
}

struct Inner {
    stored: Option<Stored>,
    load_error: Option<String>,
    errors: HashMap<String, String>,
    attention: HashSet<String>,
    measurement: Measurement,
    // Last launch's per-extension seeding lines, keyed by profile id.
    seeding: HashMap<String, String>,
    // Profiles currently launched in clean sign-in mode (zero debug flags, no control pipe).
    signin_profiles: HashSet<String>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            stored: None,
            load_error: None,
            seeding: HashMap::new(),
            errors: HashMap::new(),
            attention: HashSet::new(),
            measurement: Measurement::default(),
            signin_profiles: HashSet::new(),
        }
    }
}

pub(crate) fn init(app: &tauri::AppHandle) -> Result<BrowserManager, String> {
    let state_path = app
        .path()
        .app_config_dir()
        .map_err(|_| "Relay's settings folder is unavailable.")?
        .join("browser-manager.json");
    let profiles_dir = app
        .path()
        .app_data_dir()
        .map_err(|_| "Relay's support folder is unavailable.")?
        .join("browser-profiles");
    let chrome = chrome_binary();
    let (stored, load_error) = match load_state(&state_path) {
        Ok(Some(stored)) => (Some(stored), None),
        Ok(None) => {
            let fresh = Stored::default();
            let error = save_state(&state_path, &fresh).err();
            (Some(fresh), error)
        }
        Err(error) => (None, Some(error)),
    };
    // Credentials live in Relay's own support folder (mode 0600), never the Keychain.
    let support = app
        .path()
        .app_data_dir()
        .map_err(|_| "Relay's support folder is unavailable.")?;
    manager_gateway::init_store(support.join("manager-token.json"));
    super::seeding::init_store(support.join("extension-workers.json"));
    let gateway = Arc::new(LiveGateway::new(app.clone()));
    let authority: Arc<dyn ManagerGateway> = gateway.clone();
    let _ = install_gateway(authority);
    let shared = Arc::new(Shared {
        app: app.clone(),
        state_path,
        profiles_dir,
        chrome,
        gateway,
        children: Mutex::new(HashMap::new()),
        prepared: Mutex::new(HashMap::new()),
        inner: Mutex::new(Inner {
            stored,
            load_error,
            ..Inner::default()
        }),
    });
    let reconciler = shared.clone();
    thread::Builder::new()
        .name("relay-browser-reconcile".into())
        .spawn(move || loop {
            thread::sleep(Duration::from_secs(RECONCILE_SECONDS));
            let _ = reconcile(&reconciler);
        })
        .map_err(|_| "Relay could not start its browser reconciliation.")?;
    Ok(BrowserManager { shared })
}

fn locked(shared: &Shared) -> Result<std::sync::MutexGuard<'_, Inner>, String> {
    shared
        .inner
        .lock()
        .map_err(|_| "Browser manager state is busy.".to_string())
}

fn stored_or_error(inner: &Inner) -> Result<&Stored, String> {
    match (&inner.stored, &inner.load_error) {
        (Some(stored), _) => Ok(stored),
        (None, Some(error)) => Err(error.clone()),
        (None, None) => Err("Saved browser profiles are unavailable.".into()),
    }
}

/// Show stops launching processes, so its errors are transient. A verified process or a
/// successful activation resolves them; ownership and close holds are left untouched.
fn is_show_error(message: &str) -> bool {
    message.starts_with("Chrome is no longer running for this profile")
        || message.starts_with("macOS did not activate")
        || message.starts_with("Showing a managed Chrome profile is available only on macOS")
        || message.starts_with("This profile's Chrome process is not verified open")
}

fn clear_resolved_errors(
    errors: &mut HashMap<String, String>,
    attention: &mut HashSet<String>,
    id: &str,
) {
    let resolved = errors
        .get(id)
        .is_some_and(|message| message == IDENTITY_HOLD || is_show_error(message));
    if resolved {
        errors.remove(id);
        attention.remove(id);
    }
}

fn mutate(
    shared: &Shared,
    change: impl FnOnce(&mut Stored) -> Result<(), String>,
) -> Result<(), String> {
    let mut inner = locked(shared)?;
    let mut next = stored_or_error(&inner)?.clone();
    change(&mut next)?;
    validate_state(&next)?;
    save_state(&shared.state_path, &next)?;
    inner.stored = Some(next);
    Ok(())
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|_| "Browser manager worker interrupted.".to_string())?
}

fn finish(shared: &Shared) -> Result<Snapshot, String> {
    reconcile(shared)?;
    build_snapshot(shared)
}

// ---------------------------------------------------------------------------
// Tauri commands (local window only; remote Gateway webview cannot call these)
// ---------------------------------------------------------------------------

#[tauri::command]
pub(crate) async fn manager_snapshot(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    let shared = manager.shared.clone();
    drop(manager);
    run_blocking(move || finish(&shared)).await
}

/// Pairing is a local-window action; the raw token is handed to the auth module and never
/// stored, logged or placed in the saved snapshot. The origin is the saved, validated Gateway
/// address, so the UI passes only the token. Returns the normal manager snapshot.
#[tauri::command]
pub(crate) async fn manager_pair_gateway(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    token: String,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    let origin = required_origin(gateway_origin(window.app_handle()))?;
    let shared = manager.shared.clone();
    drop(manager);
    let view = manager_gateway::pair(&origin, &token)
        .await
        .map_err(|error| error.to_string())?;
    shared.gateway.remember(origin.clone(), view.clone());
    // Deliberate pairing may fill a missing initial generation binding. It never replaces a
    // recorded one, and never clears work or state that is already held.
    bind_after_pair(&shared, &origin, &view)?;
    shared.gateway.apply_saved_pacing(&shared).await;
    build_snapshot(&shared)
}

#[tauri::command]
pub(crate) fn manager_clear_gateway(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    origin: String,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    manager_gateway::manager_clear_gateway(window.clone(), origin)?;
    manager.shared.gateway.forget();
    build_snapshot(&manager.shared)
}

#[tauri::command]
pub(crate) fn manager_add_profiles(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    labels: Vec<String>,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    if labels.is_empty() {
        return Err("Add at least one browser profile label.".into());
    }
    mutate(&manager.shared, |stored| {
        for label in &labels {
            append_profile(stored, label)?;
        }
        Ok(())
    })?;
    finish(&manager.shared)
}

#[tauri::command]
pub(crate) fn manager_update_profile(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    profile_id: String,
    label: Option<String>,
    enabled: Option<bool>,
    unified_worker_id: Option<String>,
    image_worker_id: Option<String>,
    video_worker_id: Option<String>,
    audio_worker_id: Option<String>,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    // A label-only update passes no worker fields and never rebinds. Passing a worker field is
    // the explicit account Save that reconciles generations from a fresh authenticated view.
    let rebind = unified_worker_id.is_some()
        || image_worker_id.is_some()
        || video_worker_id.is_some()
        || audio_worker_id.is_some();
    let binding_view = if rebind {
        manager.shared.gateway.current_view()
    } else {
        None
    };
    mutate(&manager.shared, |stored| {
        let profile = stored
            .profiles
            .iter_mut()
            .find(|profile| profile.id == profile_id)
            .ok_or("Unknown browser profile.")?;
        if let Some(label) = &label {
            profile.label = validate_label(label)?;
        }
        if let Some(enabled) = enabled {
            profile.enabled = enabled;
            if !enabled && profile.desired_open {
                profile.desired_open = false;
                if profile.pid.is_some() {
                    request_close(profile, epoch_now());
                }
            }
        }
        // Bindings are frozen while this physical profile is resident or closing, so close
        // authorization always evaluates the workers that were bound when close was requested.
        // Filling a missing binding stays allowed; replacing or clearing a recorded one does not.
        let frozen = profile.pid.is_some() || profile.close_pending;
        if let Some(worker) = unified_worker_id {
            let next = normalize_worker(worker)?;
            profile.unified_worker_id = updated_binding(&profile.unified_worker_id, next, frozen)?;
        }
        if let Some(worker) = image_worker_id {
            let next = normalize_worker(worker)?;
            profile.image_worker_id = updated_binding(&profile.image_worker_id, next, frozen)?;
        }
        if let Some(worker) = video_worker_id {
            let next = normalize_worker(worker)?;
            profile.video_worker_id = updated_binding(&profile.video_worker_id, next, frozen)?;
        }
        if let Some(worker) = audio_worker_id {
            let next = normalize_worker(worker)?;
            profile.audio_worker_id = updated_binding(&profile.audio_worker_id, next, frozen)?;
        }
        if rebind {
            // The mapping is written as one atom: either exact generations for this saved
            // origin, or nothing, which leaves close unknown/held until a successful Save.
            let captured = binding_view.as_ref().and_then(|(origin, view)| {
                verified_generations(
                    view,
                    profile.unified_worker_id.as_deref(),
                    profile.image_worker_id.as_deref(),
                    profile.video_worker_id.as_deref(),
                    epoch_now(),
                )
                .map(|generations| (origin.clone(), generations))
            });
            match captured {
                Some((origin, (unified, image, video))) => {
                    profile.unified_worker_generation = unified;
                    profile.image_worker_generation = image;
                    profile.video_worker_generation = video;
                    profile.binding_origin = Some(origin);
                }
                None => {
                    profile.unified_worker_generation = None;
                    profile.image_worker_generation = None;
                    profile.video_worker_generation = None;
                    profile.binding_origin = None;
                }
            }
        }
        Ok(())
    })?;
    if rebind {
        // A deliberate rebind invalidates any earlier attempt, including one still in flight.
        manager.shared.gateway.cache().closes.remove(&profile_id);
        let shared = manager.shared.clone();
        let _ = tauri::async_runtime::spawn(async move {
            shared.gateway.apply_saved_pacing(&shared).await;
        });
    }
    // A newly saved worker id should pair at once instead of waiting for the next launch.
    if rebind {
        use tauri::Manager;
        let handle = window.app_handle().clone();
        tauri::async_runtime::spawn(async move { let _ = crate::pairing::autopair(handle).await; });
    }
    finish(&manager.shared)
}

#[tauri::command]
/// Delete a saved profile for real. This is an end-user action, not an internal clean-up: the
/// person pressed Delete, so the account and its Chrome profile are gone afterwards. An open
/// browser is refused rather than closed behind their back.
pub(crate) fn manager_delete_profile(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    profile_id: String,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    let shared = &manager.shared;
    {
        let mut guard = locked(shared)?;
        let mut stored = guard
            .stored
            .clone()
            .ok_or_else(|| guard.load_error.clone().unwrap_or_else(|| "Saved browser profiles are unavailable.".to_string()))?;
        let index = stored
            .profiles
            .iter()
            .position(|profile| profile.id == profile_id)
            .ok_or("That saved account no longer exists.")?;
        if stored.profiles[index].pid.is_some() {
            return Err("Close this browser before deleting the account.".into());
        }
        let folder = shared.profiles_dir.join(&stored.profiles[index].id);
        shared
            .prepared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&profile_id);
        stored.profiles.remove(index);
        save_state(&shared.state_path, &stored)?;
        guard.stored = Some(stored);
        if folder.exists() {
            std::fs::remove_dir_all(&folder)
                .map_err(|_| "The account was removed from the list, but its Chrome profile could not be deleted.")?;
        }
    }
    finish(shared)
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct LoadedExtension {
    id: String,
    name: String,
    version: String,
    path: String,
    enabled: bool,
}

#[derive(Serialize)]
pub(crate) struct BrowserExtensions {
    number: u32,
    label: String,
    extensions: Vec<LoadedExtension>,
}

/// Drops the last launch's seeding lines for these accounts. The seeding map is session state that
/// outlives a close, so without this a row would show the previous launch's result as this one's.
fn forget_last_launch(inner: &mut Inner, profile_ids: &[&str]) {
    for id in profile_ids {
        inner.seeding.remove(*id);
    }
}

/// Writes one dispatch/seeding line onto an account's row after an async action completes.
pub(crate) fn record_seeding(shared: &Shared, profile_id: &str, note: &str) {
    if let Ok(mut inner) = locked(shared) {
        let line = inner
            .seeding
            .get(profile_id)
            .map(|existing| format!("{existing} · {note}"))
            .unwrap_or_else(|| note.to_string());
        inner.seeding.insert(profile_id.to_string(), line);
    }
}

fn bound_worker_ids_in_stored(stored: &Stored, kind: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for profile in &stored.profiles {
        let candidate = match kind {
            "unified" => profile.unified_worker_id.as_deref(),
            "image" => profile.image_worker_id.as_deref(),
            "video" => profile.video_worker_id.as_deref(),
            "audio" => profile.audio_worker_id.as_deref(),
            _ => None,
        };
        if let Some(id) = candidate.map(str::trim).filter(|id| !id.is_empty()) {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
        }
    }
    if kind == "unified" && ids.is_empty() {
        let any_legacy_bound = stored.profiles.iter().any(|profile| {
            [
                &profile.image_worker_id,
                &profile.video_worker_id,
                &profile.audio_worker_id,
            ]
            .iter()
            .any(|id| id.as_deref().map(str::trim).is_some_and(|id| !id.is_empty()))
        });
        if any_legacy_bound {
            let fallback = super::seeding::stored("unified")
                .map(|(id, _)| id)
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| "story-studio-1".to_string());
            ids.push(fallback);
        }
    }
    ids
}

/// All bound worker ids for a kind across saved accounts, in profile order, for automatic pairing.
pub(crate) fn bound_worker_ids_for_kind(app: &tauri::AppHandle, kind: &str) -> Vec<String> {
    use tauri::Manager;
    let manager = app.state::<BrowserManager>();
    let Ok(guard) = locked(&manager.shared) else {
        return Vec::new();
    };
    let Some(stored) = guard.stored.as_ref() else {
        return Vec::new();
    };
    bound_worker_ids_in_stored(stored, kind)
}

/// The first worker id bound for a kind across saved accounts, for automatic pairing.
#[allow(dead_code)]
pub(crate) fn first_bound_worker_id(app: &tauri::AppHandle, kind: &str) -> Option<String> {
    bound_worker_ids_for_kind(app, kind).into_iter().next()
}

/// Assigns unique default `unified_worker_id` values to any saved profiles that have no bound worker yet.
pub(crate) fn ensure_default_worker_ids(app: &tauri::AppHandle) -> Result<usize, String> {
    use tauri::Manager;
    let manager = app.state::<BrowserManager>();
    let mut inner = locked(&manager.shared)?;
    let mut next = stored_or_error(&inner)?.clone();
    let mut used: Vec<String> = next
        .profiles
        .iter()
        .filter_map(|p| p.unified_worker_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let mut assigned = 0usize;
    for profile in next.profiles.iter_mut() {
        let has_any = [
            profile.unified_worker_id.as_deref(),
            profile.image_worker_id.as_deref(),
            profile.video_worker_id.as_deref(),
            profile.audio_worker_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|v| !v.trim().is_empty());
        if !has_any {
            let worker_id = default_worker_id_from_used(&profile.label, profile.number, &used);
            used.push(worker_id.clone());
            profile.unified_worker_id = Some(worker_id);
            assigned += 1;
        }
    }
    if assigned > 0 {
        validate_state(&next)?;
        save_state(&manager.shared.state_path, &next)?;
        inner.stored = Some(next);
    }
    Ok(assigned)
}

/// What Chrome registered for each open profile when Relay last prepared it. Preparation-time
/// truth: the browsing browser is ordinary Chrome and has no control pipe to ask live.
#[tauri::command]
pub(crate) fn manager_loaded_extensions(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
) -> Result<Vec<BrowserExtensions>, String> {
    super::local_only(&window)?;
    let running: Vec<(String, u32, String)> = {
        let guard = locked(&manager.shared)?;
        guard
            .stored
            .as_ref()
            .map(|stored| {
                stored
                    .profiles
                    .iter()
                    .filter(|profile| profile.pid.is_some())
                    .map(|profile| (profile.id.clone(), profile.number, profile.label.clone()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let prepared = manager
        .shared
        .prepared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok(running
        .into_iter()
        .map(|(id, number, label)| BrowserExtensions {
            number,
            label,
            extensions: prepared.get(&id).cloned().unwrap_or_default(),
        })
        .collect())
}

#[tauri::command]
pub(crate) async fn manager_open_profiles(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    profile_ids: Vec<String>,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    let shared = manager.shared.clone();
    drop(manager);
    run_blocking(move || {
        let mut rejected: Vec<(String, String)> = Vec::new();
        // (profile, whether its Chrome was already resident when Open was requested)
        let mut opened: Vec<(GatewayProfile, bool)> = Vec::new();
        mutate(&shared, |stored| {
            for id in &profile_ids {
                let profile = stored
                    .profiles
                    .iter_mut()
                    .find(|profile| &profile.id == id)
                    .ok_or("Unknown browser profile.")?;
                if !profile.enabled {
                    rejected.push((profile.id.clone(), "This profile is disabled.".into()));
                    continue;
                }
                if profile.close_pending {
                    // Open during a close queues instead of refusing: the launch happens on the
                    // reconcile pass after the old process is gone.
                    profile.desired_open = true;
                    continue;
                }
                // Only local Chrome intent is saved; Gateway dispatch stays Gateway's decision.
                let resident = profile.pid.is_some();
                profile.desired_open = true;
                profile.open_failures = 0;
                clear_close(profile);
                opened.push((GatewayProfile::from_stored(profile), resident));
            }
            Ok(())
        })?;
        {
            let mut inner = locked(&shared)?;
            for (id, reason) in rejected {
                inner.errors.insert(id.clone(), reason);
                inner.attention.remove(&id);
            }
        }
        {
            // A new open intent drops any earlier close attempt so a later close cannot inherit it.
            let mut cache = shared.gateway.cache();
            for (profile, _) in &opened {
                cache.closes.remove(&profile.id);
            }
        }
        {
            // And any earlier seeding line: the row must not show last launch's result as this one's.
            // Taken after the cache guard is gone; reconcile holds the state lock and then this cache,
            // so nesting them the other way round would be a deadlock.
            let mut inner = locked(&shared)?;
            for (profile, resident) in &opened {
                if !resident {
                    inner.signin_profiles.remove(&profile.id);
                }
            }
            let ids: Vec<&str> = opened.iter().map(|(profile, _)| profile.id.as_str()).collect();
            forget_last_launch(&mut inner, &ids);
        }
        // Dispatch is Gateway's switch and starts off; opening a browser turns it on for its workers.
        {
            let targets: Vec<(String, Vec<String>)> = opened
                .iter()
                .filter_map(|(profile, _)| {
                    let mut ids = Vec::new();
                    for id in [
                        profile.unified_worker_id.clone(),
                        profile.image_worker_id.clone(),
                        profile.video_worker_id.clone(),
                        profile.audio_worker_id.clone(),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        let trimmed = id.trim();
                        if !trimmed.is_empty() && !ids.iter().any(|existing| existing == trimmed) {
                            ids.push(trimmed.to_string());
                        }
                    }
                    (!ids.is_empty()).then(|| (profile.id.clone(), ids))
                })
                .collect();
            if !targets.is_empty() {
                let shared = shared.clone();
                tauri::async_runtime::spawn(async move {
                    for (profile_id, ids) in targets {
                        let note = match crate::pairing::enable_dispatch_for(&ids).await {
                            Ok(()) => format!("Dispatch on for {}", ids.join(", ")),
                            Err(error) => format!("Dispatch off — {error}; jobs will not be claimed"),
                        };
                        record_seeding(&shared, &profile_id, &note);
                    }
                });
            }
        }
        let snapshot = finish(&shared)?;
        // Seeding happens when a profile is prepared, before its browser starts. A browser that was
        // already resident keeps the connection it was prepared with: say so instead of implying it
        // picked up a token saved since.
        {
            let (directories, _) = super::extensions::loadable_extensions(&shared.app);
            let machine = super::pairing::read_endpoint()
                .ok()
                .flatten()
                .map(|endpoint| endpoint.machine_id)
                .unwrap_or_default();
            if let (Some(origin), false) = (gateway_origin(&shared.app), directories.is_empty()) {
                let fingerprint = prepared_fingerprint(&directories, &origin, &machine);
                let stale: Vec<String> = {
                    let inner = locked(&shared)?;
                    opened
                        .iter()
                        .filter(|(_, resident)| *resident)
                        .filter(|(profile, _)| {
                            inner
                                .stored
                                .as_ref()
                                .and_then(|stored| stored.profiles.iter().find(|stored| stored.id == profile.id))
                                .and_then(|stored| stored.prepared.clone())
                                .as_deref()
                                != Some(fingerprint.as_str())
                        })
                        .map(|(profile, _)| profile.id.clone())
                        .collect()
                };
                for id in stale {
                    record_seeding(
                        &shared,
                        &id,
                        "the saved worker connection or extension version changed; close and open this account to apply it",
                    );
                }
            }
        }
        // Opening never authorizes jobs. A profile that was already resident is activated by pid,
        // which brings its own windows forward and cannot resume paused or held work.
        let targets = {
            let inner = locked(&shared)?;
            let stored = stored_or_error(&inner)?;
            opened
                .iter()
                .filter(|(profile, resident)| {
                    *resident && inner.measurement.alive.contains(&profile.id)
                })
                .filter_map(|(profile, _)| {
                    stored
                        .profiles
                        .iter()
                        .find(|entry| entry.id == profile.id)
                        .and_then(|entry| entry.pid)
                        .map(|pid| (profile.id.clone(), pid))
                })
                .collect::<Vec<_>>()
        };
        let mut shown = Vec::new();
        let mut failures: Vec<(String, String)> = Vec::new();
        for (id, pid) in targets {
            match show(pid) {
                Ok(()) => shown.push(id),
                Err(reason) => failures.push((id, reason)),
            }
        }
        {
            let mut inner = locked(&shared)?;
            let inner = &mut *inner;
            for id in &shown {
                clear_resolved_errors(&mut inner.errors, &mut inner.attention, id);
            }
            for (id, reason) in failures {
                inner.errors.insert(id, reason);
            }
        }
        Ok(snapshot)
    })
    .await
}

/// Launches one profile's Chrome cleanly with zero debugging flags and no control pipe so
/// Google Sign-In works without "This browser or app may not be secure". Extensions are not
/// loaded and dispatch is not enabled; close and click Open to resume worker mode.
#[tauri::command]
pub(crate) async fn manager_open_signin_profile(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    profile_id: String,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    let shared = manager.shared.clone();
    drop(manager);
    run_blocking(move || {
        let chrome = shared
            .chrome
            .clone()
            .ok_or_else(|| "Google Chrome was not found in Applications; no profile was started.".to_string())?;
        reconcile(&shared)?;
        {
            let mut inner = locked(&shared)?;
            let mut stored = stored_or_error(&inner)?.clone();
            let profile = stored
                .profiles
                .iter_mut()
                .find(|profile| profile.id == profile_id)
                .ok_or("Unknown browser profile.")?;
            if !profile.enabled {
                return Err("This profile is disabled.".into());
            }
            if profile.close_pending {
                return Err(
                    "Close is still finishing for this profile; wait for Chrome to exit before opening for sign-in."
                        .into(),
                );
            }
            if profile.pid.is_some() {
                return Err(
                    "Close this browser before opening it in sign-in mode (no flags).".into(),
                );
            }
            profile.desired_open = true;
            profile.open_failures = 0;
            clear_close(profile);
            launch_signin(&shared, profile, &chrome)?;
            validate_state(&stored)?;
            save_state(&shared.state_path, &stored)?;
            inner.stored = Some(stored);
            inner.errors.remove(&profile_id);
            inner.attention.remove(&profile_id);
            inner.signin_profiles.insert(profile_id.clone());
            inner.seeding.insert(
                profile_id.clone(),
                "Sign-in mode (no debugging flags, no extensions loaded). Sign into Google, then close and click Open for worker mode."
                    .into(),
            );
        }
        shared.gateway.cache().closes.remove(&profile_id);
        finish(&shared)
    })
    .await
}

/// Show activates the exact managed profile's own running process. It cannot launch Chrome,
/// creates no managed process, submits no job and never touches dispatch.
#[tauri::command]
pub(crate) fn manager_show_profiles(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    profile_ids: Vec<String>,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    reconcile(&manager.shared)?;
    let mut shows: Vec<(String, u32)> = Vec::new();
    let mut failures: Vec<(String, String)> = Vec::new();
    {
        let inner = locked(&manager.shared)?;
        let stored = stored_or_error(&inner)?;
        for id in &profile_ids {
            let Some(profile) = stored.profiles.iter().find(|profile| &profile.id == id) else {
                return Err("Unknown browser profile.".into());
            };
            match profile.pid.filter(|_| inner.measurement.alive.contains(id)) {
                Some(pid) => shows.push((id.clone(), pid)),
                None => failures.push((
                    id.clone(),
                    "This profile's Chrome process is not verified open, so nothing was activated."
                        .into(),
                )),
            }
        }
    }
    let mut shown = Vec::new();
    for (id, pid) in shows {
        match show(pid) {
            Ok(()) => shown.push(id),
            Err(reason) => failures.push((id, reason)),
        }
    }
    {
        let mut inner = locked(&manager.shared)?;
        let inner = &mut *inner;
        for id in &shown {
            clear_resolved_errors(&mut inner.errors, &mut inner.attention, id);
        }
        for (id, reason) in failures {
            inner.errors.insert(id, reason);
        }
    }
    // A resident browser keeps the connection it was prepared with; nothing to re-seed live.
    build_snapshot(&manager.shared)
}

#[tauri::command]
pub(crate) async fn manager_close_profiles(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    profile_ids: Vec<String>,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    let shared = manager.shared.clone();
    drop(manager);
    run_blocking(move || {
        mutate(&shared, |stored| {
            for id in &profile_ids {
                let profile = stored
                    .profiles
                    .iter_mut()
                    .find(|profile| &profile.id == id)
                    .ok_or("Unknown browser profile.")?;
                profile.desired_open = false;
                profile.open_failures = 0;
                request_close(profile, epoch_now());
            }
            Ok(())
        })?;
        // Tell Gateway to stop dispatching now; the deadline below never waits for the answer.
        stop_dispatch(&shared, &profile_ids);
        reconcile(&shared)?;
        let pending_pids: Vec<u32> = {
            let inner = locked(&shared)?;
            let stored = stored_or_error(&inner)?;
            profile_ids
                .iter()
                .filter_map(|id| {
                    let profile = stored.profiles.iter().find(|profile| &profile.id == id)?;
                    (profile.close_pending).then_some(profile.pid).flatten()
                })
                .collect()
        };
        if !pending_pids.is_empty() {
            for _ in 0..8 {
                if !pending_pids.iter().any(|&pid| pid_running(&shared, pid)) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        finish(&shared)
    })
    .await
}

/// Tells Gateway to stop dispatching to these accounts' workers. Fire-and-forget by design: a
/// close or a force close never waits on Gateway's answer.
fn stop_dispatch(shared: &Shared, profile_ids: &[String]) {
    let targets: Vec<Vec<String>> = {
        let Ok(inner) = locked(shared) else { return };
        let Ok(stored) = stored_or_error(&inner) else { return };
        profile_ids
            .iter()
            .filter_map(|id| {
                let profile = stored.profiles.iter().find(|profile| &profile.id == id)?;
                Some(bound_worker_ids(profile))
            })
            .filter(|ids| !ids.is_empty())
            .collect()
    };
    for ids in targets {
        tauri::async_runtime::spawn(async move {
            let _ = crate::pairing::disable_dispatch_for(&ids).await;
        });
    }
}

/// The non-empty worker ids bound to one account.
fn bound_worker_ids(profile: &StoredProfile) -> Vec<String> {
    let mut ids = Vec::new();
    for id in [
        profile.unified_worker_id.clone(),
        profile.image_worker_id.clone(),
        profile.video_worker_id.clone(),
        profile.audio_worker_id.clone(),
    ]
    .into_iter()
    .flatten()
    {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !ids.iter().any(|existing| existing == trimmed) {
            ids.push(trimmed.to_string());
        }
    }
    ids
}

/// Explicit owner force close. Only a verified Relay-owned process with Gateway's fresh
/// safe-to-close acknowledgement is killed; a refusal never falls back to SIGKILL.
#[tauri::command]
pub(crate) async fn manager_force_close_profiles(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    profile_ids: Vec<String>,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    let shared = manager.shared.clone();
    drop(manager);
    run_blocking(move || {
        reconcile(&shared)?;
        let chrome = shared.chrome.clone();
        let mut forced: Vec<(String, u32)> = Vec::new();
        let mut failures: Vec<(String, String)> = Vec::new();
        {
            let inner = locked(&shared)?;
            let stored = stored_or_error(&inner)?;
            // Validate every id before anything is stopped, so one typo cannot half-apply a kill.
            if profile_ids
                .iter()
                .any(|id| !stored.profiles.iter().any(|profile| &profile.id == id))
            {
                return Err("Unknown browser profile.".into());
            }
            for id in &profile_ids {
                let profile = stored
                    .profiles
                    .iter()
                    .find(|profile| &profile.id == id)
                    .ok_or("Unknown browser profile.")?;
                let Some(pid) = profile.pid else {
                    failures.push((
                        id.clone(),
                        "This account is not open, so there is nothing to force close.".into(),
                    ));
                    continue;
                };
                let owned = inner
                    .measurement
                    .rows
                    .get(&pid)
                    .map(|row| ownership(row, profile, chrome.as_deref()) == Ownership::Verified)
                    .unwrap_or(false);
                let input = GatewayProfile::from_stored(profile);
                match force_close_action(owned, paid_work_block(&input)) {
                    Ok(()) => forced.push((id.clone(), pid)),
                    Err(reason) => failures.push((id.clone(), reason)),
                }
            }
        }
        let mut closed = Vec::new();
        for (id, pid) in forced {
            match force_terminate(pid) {
                Ok(()) => closed.push(id),
                Err(reason) => failures.push((id, reason)),
            }
        }
        if !closed.is_empty() {
            mutate(&shared, |stored| {
                for id in &closed {
                    let profile = stored
                        .profiles
                        .iter_mut()
                        .find(|profile| &profile.id == id)
                        .ok_or("Unknown browser profile.")?;
                    profile.desired_open = false;
                    clear_close(profile);
                    profile.open_failures = 0;
                    // The killed process is already gone; its pid must not read as a later close.
                    forget_process(profile);
                }
                Ok(())
            })?;
        }
        {
            let mut inner = locked(&shared)?;
            for id in &closed {
                inner.errors.insert(
                    id.clone(),
                    "Force closed by you. Open tabs were lost; Chrome can restore its session next launch."
                        .into(),
                );
                inner.attention.remove(id);
            }
            for (id, reason) in failures {
                inner.errors.insert(id, reason);
            }
        }
        if !closed.is_empty() {
            let mut cache = shared.gateway.cache();
            for id in &closed {
                cache.closes.remove(id);
            }
            // A force close kills the browser that was claiming these workers. Without this, Gateway
            // keeps assigning to a worker whose browser is gone: the job is accepted, no Relay can
            // claim it, and nothing reports an error. Close already does this; force close must too.
            stop_dispatch(&shared, &closed);
        }
        finish(&shared)
    })
    .await
}

#[tauri::command]
pub(crate) async fn manager_save_settings(
    window: WebviewWindow,
    manager: State<'_, BrowserManager>,
    memory_budget_mb: Option<u64>,
    reserve_mb: u64,
    max_active: Option<u32>,
    pause_min_seconds: f64,
    pause_max_seconds: f64,
) -> Result<Snapshot, String> {
    super::local_only(&window)?;
    mutate(&manager.shared, |stored| {
        stored.settings = StoredSettings {
            memory_budget_mb,
            reserve_mb,
            max_active,
            pause_min_seconds,
            pause_max_seconds,
            // The measured size is not a user setting: saving pacing must not erase it.
            measured_per_profile_mb: stored.settings.measured_per_profile_mb,
        };
        Ok(())
    })?;
    let shared = manager.shared.clone();
    drop(manager);
    shared.gateway.apply_saved_pacing(&shared).await;
    finish(&shared)
}

// ---------------------------------------------------------------------------
// Snapshot assembly
// ---------------------------------------------------------------------------

fn build_snapshot(shared: &Shared) -> Result<Snapshot, String> {
    let (stored, errors, attention, measurement, seeding, signin_profiles) = {
        let inner = locked(shared)?;
        let stored = stored_or_error(&inner)?.clone();
        (
            stored,
            inner.errors.clone(),
            inner.attention.clone(),
            inner.measurement.clone(),
            inner.seeding.clone(),
            inner.signin_profiles.clone(),
        )
    };
    let gateway_profiles = gateway_profiles(&stored);
    let (readings, support) = match authority() {
        Some(authority) => (
            authority.read(&gateway_profiles),
            authority.support(&gateway_profiles, &saved_pacing(&stored.settings)),
        ),
        None => (HashMap::new(), GatewaySupport::unavailable()),
    };
    let mut queued = 0u32;
    let profiles = stored
        .profiles
        .iter()
        .map(|profile| {
            let alive = measurement.alive.contains(&profile.id);
            let state = process_state(profile, alive);
            if state == "queued" {
                queued = queued.saturating_add(1);
            }
            ProfileSnapshot {
                id: profile.id.clone(),
                number: profile.number,
                label: profile.label.clone(),
                enabled: profile.enabled,
                seeding: seeding.get(&profile.id).cloned(),
                desired_open: profile.desired_open,
                process_state: state,
                process_id: if alive { profile.pid } else { None },
                memory_mb: measurement.profile_mb.get(&profile.id).copied(),
                close_pending: profile.close_pending,
                close_requested_at: profile.close_requested_at,
                error: errors.get(&profile.id).cloned(),
                attention: attention.contains(&profile.id)
                    || readings
                        .get(&profile.id)
                        .is_some_and(|reading| reading.attention),
                signin_mode: alive && signin_profiles.contains(&profile.id),
                signin_opened: profile.signin_opened,
                gateway: gateway_snapshot(profile, readings.get(&profile.id)),
            }
        })
        .collect();
    let reason = if !measurement.processes_ok {
        Some("Process memory cannot be measured, so no profile was started.".into())
    } else if measurement.available_mb.is_none() {
        Some("Available memory cannot be measured, so no profile was started.".into())
    } else if queued > 0 {
        Some(format!(
            "{queued} profile(s) queued for measured memory headroom."
        ))
    } else {
        None
    };
    Ok(Snapshot {
        profiles,
        memory: MemorySnapshot {
            physical_mb: measurement.physical_mb,
            available_mb: measurement.available_mb,
            budget_mb: stored.settings.memory_budget_mb,
            used_mb: measurement.used_mb,
            per_profile_mb: measurement.per_profile_mb,
            queued,
            reason,
        },
        settings: SettingsSnapshot {
            memory_budget_mb: stored.settings.memory_budget_mb,
            reserve_mb: stored.settings.reserve_mb,
            max_active: stored.settings.max_active,
            pause_min_seconds: stored.settings.pause_min_seconds,
            pause_max_seconds: stored.settings.pause_max_seconds,
        },
        support: SupportSnapshot {
            native: true,
            chrome_available: shared.chrome.is_some(),
            telemetry_authorized: support.telemetry_authorized,
            telemetry_error: support.telemetry_error,
            manager_paired: support.manager_paired,
            pacing_applied: support.pacing_applied,
            pacing_error: support.pacing_error,
        },
    })
}

fn process_state(profile: &StoredProfile, alive: bool) -> &'static str {
    if profile.pid.is_some() {
        if !alive {
            if profile.pid_started.is_none() {
                "opening"
            } else {
                "error"
            }
        } else if profile.close_pending && !profile.desired_open {
            "closing"
        } else if profile.pid_started.is_none() {
            "opening"
        } else {
            "open"
        }
    } else if profile.desired_open {
        if profile.open_failures >= MAX_OPEN_ATTEMPTS {
            "error"
        } else {
            "queued"
        }
    } else {
        "closed"
    }
}

fn gateway_snapshot(profile: &StoredProfile, reading: Option<&GatewayReading>) -> GatewaySnapshot {
    let reading = reading.cloned().unwrap_or_default();
    GatewaySnapshot {
        connection: reading.connection.unwrap_or_else(|| "unknown".into()),
        connection_state: reading.connection_state,
        sign_in: reading.sign_in.unwrap_or_else(|| "unknown".into()),
        readiness: reading.readiness.unwrap_or_else(|| "unknown".into()),
        activity: reading.activity.unwrap_or_else(|| "unknown".into()),
        provider: reading.provider,
        account_id: reading.account_id,
        unified_worker_id: profile.unified_worker_id.clone(),
        image_worker_id: profile.image_worker_id.clone(),
        video_worker_id: profile.video_worker_id.clone(),
        audio_worker_id: profile.audio_worker_id.clone(),
        observed_at: reading.observed_at,
        credits: reading.credits,
        next_eligible_at: reading.next_eligible_at,
        gateway_enabled: reading.gateway_enabled,
        reserved: reading.reserved,
        available: reading.available,
    }
}

// ---------------------------------------------------------------------------
// Reconciliation: ownership, admission, graceful close
// ---------------------------------------------------------------------------

/// May Relay begin this profile's Chrome right now? The update hold is one of the conditions,
/// so taking a hold closes the start path — queued work stays queued, nothing new claims — in
/// the one place every launch already passes through.
fn may_start(profile: &StoredProfile, held: bool) -> bool {
    !held && profile.desired_open && profile.pid.is_none() && !profile.close_pending
}

/// The order admission visits the accounts this pass: starting after the account
/// admitted last, wrapping around, so a freed slot goes to the account that has
/// waited longest instead of the first in the list every time.
fn admission_order(profiles: &[StoredProfile], last_admitted_number: Option<u32>) -> Vec<usize> {
    let start = last_admitted_number
        .and_then(|number| profiles.iter().position(|profile| profile.number == number))
        .map_or(0, |index| index + 1);
    (start..profiles.len()).chain(0..start).collect()
}

/// Work Relay is inside right now: a Chrome it is starting or one it is stopping. A queued
/// profile is not in flight — queued work stays queued and the next start launches it.
/// `resumable` reads the persisted intent straight from the row, so every piece this reports
/// keeps an id the next start follows unless that intent itself is missing.
fn in_flight(profiles: &[StoredProfile]) -> Vec<crate::maintenance::InFlight> {
    profiles
        .iter()
        .filter(|profile| {
            profile.close_pending || (profile.pid.is_some() && profile.pid_started.is_none())
        })
        .map(|profile| crate::maintenance::InFlight {
            id: profile.id.clone(),
            resumable: profile.close_pending || profile.desired_open,
        })
        .collect()
}

/// The update hold's view of Relay's own work, read under the state lock so a launch already
/// inside `reconcile` has finished and its pid is on disk before the hold answers.
pub(crate) fn hold_work(
    manager: &BrowserManager,
) -> Result<Vec<crate::maintenance::InFlight>, String> {
    let guard = locked(&manager.shared)?;
    Ok(in_flight(stored_or_error(&guard)?.profiles.as_slice()))
}

/// Accounts that want to open but have no Chrome yet: work waiting for memory or
/// a free slot. The hold reports this so queued work never reads as idle.
pub(crate) fn waiting_count(manager: &BrowserManager) -> Result<u32, String> {
    let guard = locked(&manager.shared)?;
    Ok(stored_or_error(&guard)?
        .profiles
        .iter()
        .filter(|profile| waiting(profile))
        .count() as u32)
}

/// A row that resumes by itself: it wants to open, has no Chrome, is not closing, and has not
/// used up its attempts. A row at `MAX_OPEN_ATTEMPTS` is never relaunched by reconcile — it waits
/// for a person to press Open — so counting it would promise a resume that never comes.
fn waiting(profile: &StoredProfile) -> bool {
    profile.desired_open
        && profile.pid.is_none()
        && !profile.close_pending
        && profile.open_failures < MAX_OPEN_ATTEMPTS
}

/// What one admission pass did: whether anything started, and the account rotation resumes after.
struct Admitted {
    launched: bool,
    last_admitted: Option<u32>,
}

/// One admission pass: visit the accounts in rotation, start the ones memory allows, and record
/// what each refusal or failure said. A launch before any footprint was measured ends the pass,
/// so the next account is admitted against a real number rather than a guess.
#[allow(clippy::too_many_arguments)]
fn admit_pass(
    profiles: &mut [StoredProfile],
    settings: &StoredSettings,
    measurement: &Measurement,
    last_admitted: Option<u32>,
    held: bool,
    errors: &mut HashMap<String, String>,
    attention: &mut HashSet<String>,
    seeding_rows: &mut HashMap<String, String>,
    log: impl Fn(&str),
    mut start: impl FnMut(&mut StoredProfile) -> Result<(Vec<String>, Vec<String>), String>,
) -> Admitted {
    let mut resident = measurement.alive.len() as u32;
    let mut used = measurement.used_mb;
    let mut estimate = measurement
        .per_profile_mb
        .or(settings.measured_per_profile_mb);
    let mut probe_opened = false;
    let mut launched = false;
    let mut last_admitted = last_admitted;
    for index in admission_order(profiles, last_admitted) {
        if probe_opened {
            break;
        }
        let profile = &profiles[index];
        if !may_start(profile, held) {
            continue;
        }
        if profile.open_failures >= MAX_OPEN_ATTEMPTS {
            errors.insert(profile.id.clone(), exit_message(profile.open_failures));
            attention.insert(profile.id.clone());
            continue;
        }
        let admission = Admission {
            max_active: settings.max_active,
            available_mb: measurement.available_mb,
            reserve_mb: settings.reserve_mb,
            budget_mb: settings.memory_budget_mb,
            used_mb: used,
            per_profile_mb: estimate,
        };
        match admission_reason(&admission, resident) {
            Err(reason) => {
                // The numbers only exist at the moment of refusal; write them down so the
                // question "how much does it need, and how much is there" is answerable
                // from a file rather than from a screen nobody can open.
                log(&format!(
                    "admission refused for profile {}: {reason} — room {} MB, reserve {} MB, available {} MB, budget {}, measured per profile {} MB",
                    profile.id,
                    admission_room_mb(&admission).map_or("unknown".to_string(), |mb| format!("{mb}")),
                    admission.reserve_mb,
                    admission.available_mb.map_or("unknown".to_string(), |mb| format!("{mb}")),
                    admission.budget_mb.map_or("none".to_string(), |mb| format!("{mb} MB")),
                    admission.per_profile_mb.map_or("not measured yet".to_string(), |mb| format!("{mb}")),
                ));
                errors.insert(profile.id.clone(), reason);
                attention.remove(&profile.id);
            }
            Ok(()) => {
                let id = profile.id.clone();
                match start(&mut profiles[index]) {
                    Ok((problems, seeding)) => {
                        launched = true;
                        errors.remove(&id);
                        attention.remove(&id);
                        if !seeding.is_empty() {
                            seeding_rows.insert(id.clone(), seeding.join(" · "));
                        }
                        if let Some(first) = problems.first() {
                            log(&format!("extensions not prepared for profile {id}: {}", problems.join("; ")));
                            errors.insert(
                                id.clone(),
                                format!("Chrome opened, but its extensions were not fully prepared: {first}"),
                            );
                        }
                        last_admitted = Some(profiles[index].number);
                        resident = resident.saturating_add(1);
                        match estimate {
                            Some(value) => {
                                used = used.map(|current| current.saturating_add(value));
                            }
                            None => probe_opened = true,
                        }
                    }
                    Err(reason) => {
                        errors.insert(id.clone(), reason);
                        attention.insert(id);
                    }
                }
            }
        }
    }
    Admitted { launched, last_admitted }
}

/// One line in lifecycle.log for the update hold's own milestones.
pub(crate) fn log_line(manager: &BrowserManager, line: &str) {
    lifecycle_log(&manager.shared, line);
}

fn reconcile(shared: &Shared) -> Result<(), String> {
    let mut guard = locked(shared)?;
    let load_error = guard.load_error.clone();
    let Some(mut stored) = guard.stored.clone() else {
        return Err(load_error.unwrap_or_else(|| "Saved browser profiles are unavailable.".into()));
    };
    let chrome = shared.chrome.clone();
    let mut changed = false;
    // Reap exited spawn leases, then retry identity for launches whose first ps lookup missed.
    // The retained Child proves this exact pid is still ours, so no persisted pid is ever adopted.
    {
        let mut children = shared
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        children.retain(|_, lease| lease.child.try_wait().is_ok_and(|status| status.is_none()));
    }
    for profile in stored.profiles.iter_mut() {
        if profile.pid_started.is_some() {
            continue;
        }
        if let (Some(pid), Some(binary)) = (profile.pid, profile.binary.as_deref()) {
            if let Some(started) = leased_identity(shared, pid, binary) {
                profile.pid_started = Some(started);
                changed = true;
            }
        }
    }
    let mut measurement = measure(&stored, chrome.as_deref());
    let mut errors = std::mem::take(&mut guard.errors);
    let mut attention = std::mem::take(&mut guard.attention);
    let mut signin_profiles = std::mem::take(&mut guard.signin_profiles);
    let mut seeding_rows: HashMap<String, String> = HashMap::new();

    for profile in stored.profiles.iter_mut() {
        let ownership = profile.pid.map(|pid| {
            let recorded = measurement
                .rows
                .get(&pid)
                .map(|row| ownership(row, profile, chrome.as_deref()));
            if recorded == Some(Ownership::Verified) {
                Ownership::Verified
            } else if leased_running(shared, pid) {
                // The retained child proves this exact process is ours but ps has not confirmed
                // it yet: hold, never clear the pid or relaunch while Chrome may be live.
                Ownership::Unverified
            } else {
                recorded.unwrap_or(Ownership::Reused)
            }
        });
        let mut owned = false;
        match ownership {
            Some(Ownership::Verified) => {
                owned = true;
                clear_resolved_errors(&mut errors, &mut attention, &profile.id);
                if profile.open_failures != 0 {
                    profile.open_failures = 0;
                    changed = true;
                    errors.remove(&profile.id);
                    attention.remove(&profile.id);
                }
            }
            Some(Ownership::Unverified) => {
                // Our binary but no recorded launch time: hold, never adopt, stop or restart it.
                errors.insert(profile.id.clone(), IDENTITY_HOLD.into());
                attention.insert(profile.id.clone());
            }
            Some(Ownership::Reused) | None if profile.pid.is_some() => {
                let wanted = profile.desired_open;
                let was_signin = signin_profiles.remove(&profile.id);
                // Say so rather than forgetting silently: a pid we cannot verify is an orphan we
                // found, and the next reader should be able to see it happened.
                if let Some(pid) = profile.pid {
                    lifecycle_log(shared, &format!(
                        "launch: dropped recorded Chrome pid {pid} for profile {} — it no longer matches Relay's own process",
                        profile.id
                    ));
                }
                forget_process(profile);
                changed = true;
                if was_signin && !profile.close_pending {
                    profile.desired_open = false;
                    profile.open_failures = 0;
                    clear_close(profile);
                    errors.remove(&profile.id);
                    attention.remove(&profile.id);
                    seeding_rows.insert(
                        profile.id.clone(),
                        "Sign-in browser closed — click Open to start worker mode with extensions."
                            .into(),
                    );
                } else if wanted && !profile.close_pending {
                    profile.open_failures = profile.open_failures.saturating_add(1);
                    errors.insert(profile.id.clone(), exit_message(profile.open_failures));
                    if profile.open_failures >= MAX_OPEN_ATTEMPTS {
                        attention.insert(profile.id.clone());
                    }
                } else {
                    clear_close(profile);
                    // The close finished or was abandoned here; its attempt must not be inherited.
                    shared.gateway.cache().closes.remove(&profile.id);
                    errors.remove(&profile.id);
                    attention.remove(&profile.id);
                }
            }
            _ => {}
        }
        if profile.close_pending {
            if profile.pid.is_none() {
                clear_close(profile);
                changed = true;
                shared.gateway.cache().closes.remove(&profile.id);
                errors.remove(&profile.id);
            } else {
                let pid = profile.pid.unwrap_or_default();
                let leased = !owned && leased_running(shared, pid);
                match close_action(owned, leased) {
                    CloseAction::Owned => {
                        let input = GatewayProfile::from_stored(profile);
                        // A local close never asks Gateway first: the deadline below is the safety
                        // net. Explicit paid work still blocks every escalation, exactly like Force.
                        let paid = paid_work_block(&input);
                        let age = profile
                            .close_requested_at
                            .map(|at| (epoch_now() - at).max(0.0))
                            .unwrap_or(0.0);
                        match close_step(age, paid.is_some(), true) {
                            CloseStep::Wait => {
                                let reason = paid
                                    .unwrap_or_else(|| "Chrome is still closing.".into());
                                errors.insert(profile.id.clone(), reason);
                            }
                            // The browsing browser has no control pipe; SIGTERM is its normal clean close.
                            CloseStep::Term => match terminate(pid) {
                                Ok(()) => {
                                    if let Some(reason) = term_retry_error(age) {
                                        errors.insert(profile.id.clone(), reason.into());
                                    } else {
                                        errors.remove(&profile.id);
                                    }
                                }
                                Err(reason) => {
                                    errors.insert(profile.id.clone(), reason);
                                }
                            },
                            CloseStep::Force => match force_terminate(pid) {
                                Ok(()) => {
                                    errors.insert(
                                        profile.id.clone(),
                                        "Chrome ignored the close request; Relay is forcing this account closed.".into(),
                                    );
                                }
                                Err(reason) => {
                                    errors.insert(profile.id.clone(), reason);
                                }
                            },
                            CloseStep::GiveUp => {
                                // Never leave a row stuck on a close that will not happen: say what
                                // happened and keep Open/Delete usable.
                                clear_close(profile);
                                changed = true;
                                shared.gateway.cache().closes.remove(&profile.id);
                                errors.insert(
                                    profile.id.clone(),
                                    format!(
                                        "Chrome pid {pid} did not exit after a forced close; Relay keeps the account usable — Open again to retry the close."
                                    ),
                                );
                                attention.insert(profile.id.clone());
                            }
                        }
                    }
                    CloseAction::Leased => {
                        // ps has not confirmed this newly spawned pid yet, but the retained child proves
                        // it is ours. Try graceful SIGTERM first; only kill after CLOSE_KILL_AFTER_SECONDS.
                        let age = profile
                            .close_requested_at
                            .map(|at| (epoch_now() - at).max(0.0))
                            .unwrap_or(0.0);
                        if age < CLOSE_KILL_AFTER_SECONDS {
                            match terminate(pid) {
                                Ok(()) => {
                                    if let Some(reason) = term_retry_error(age) {
                                        errors.insert(profile.id.clone(), reason.into());
                                    } else {
                                        errors.remove(&profile.id);
                                    }
                                }
                                Err(reason) => {
                                    errors.insert(profile.id.clone(), reason);
                                }
                            }
                        } else if let Some(mut lease) = shared
                            .children
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&pid)
                        {
                            let _ = lease.child.kill();
                            shared
                                .children
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .insert(pid, lease);
                            errors.insert(
                                profile.id.clone(),
                                "Chrome ignored the close request; Relay is forcing this account closed.".into(),
                            );
                        }
                    }
                    CloseAction::None => {}
                }
            }
        }
    }

    let settings = stored.settings.clone();
    let mut last_admitted = stored.last_admitted;
    let mut launched = false;
    if let Some(chrome_path) = chrome.as_deref() {
        let admitted = admit_pass(
            &mut stored.profiles,
            &settings,
            &measurement,
            last_admitted,
            crate::maintenance::paused(),
            &mut errors,
            &mut attention,
            &mut seeding_rows,
            |line| lifecycle_log(shared, line),
            |profile| launch(shared, profile, chrome_path),
        );
        launched = admitted.launched;
        last_admitted = admitted.last_admitted;
    } else {
        for profile in stored.profiles.iter_mut() {
            if profile.desired_open && profile.pid.is_none() && !profile.close_pending {
                errors.insert(
                    profile.id.clone(),
                    "Google Chrome was not found in Applications; no profile was started.".into(),
                );
            }
        }
    }
    if launched {
        changed = true;
    }
    if stored.last_admitted != last_admitted {
        stored.last_admitted = last_admitted;
        changed = true;
    }

    if launched {
        // Re-measure so admission and the snapshot see the new processes. Identity was recorded
        // at launch; it is never adopted later from a possibly reused pid.
        measurement = measure(&stored, chrome.as_deref());
    }
    if let Some(measured) = measurement.per_profile_mb {
        if stored.settings.measured_per_profile_mb != Some(measured) {
            stored.settings.measured_per_profile_mb = Some(measured);
            changed = true;
        }
    }
    let saved = if changed {
        save_state(&shared.state_path, &stored)
    } else {
        Ok(())
    };
    guard.stored = Some(stored);
    guard.measurement = measurement;
    guard.errors = errors;
    guard.attention = attention;
    guard.signin_profiles = signin_profiles;
    for (id, line) in seeding_rows {
        guard.seeding.insert(id, line);
    }
    saved
}

const CLOSE_GRACE_SECONDS: f64 = 10.0;
const CLOSE_KILL_AFTER_SECONDS: f64 = 15.0;
const CLOSE_GIVE_UP_SECONDS: f64 = 20.0;

/// A close is bounded: graceful first, then one SIGTERM window, then SIGKILL, then an
/// honest give-up. Paid work blocks every step, exactly as it blocks Force close.
#[derive(Debug, PartialEq)]
pub(crate) enum CloseStep {
    Wait,
    Term,
    Force,
    GiveUp,
}

#[derive(Debug, PartialEq)]
enum CloseAction {
    Owned,
    Leased,
    None,
}

fn close_action(owned: bool, leased: bool) -> CloseAction {
    if owned {
        CloseAction::Owned
    } else if leased {
        CloseAction::Leased
    } else {
        CloseAction::None
    }
}

fn term_retry_error(age: f64) -> Option<&'static str> {
    (age >= CLOSE_GRACE_SECONDS)
        .then_some("Chrome did not quit in time; Relay asked it again to close.")
}

pub(crate) fn close_step(age: f64, paid_blocked: bool, authorized: bool) -> CloseStep {
    if paid_blocked {
        return CloseStep::Wait;
    }
    if age >= CLOSE_GIVE_UP_SECONDS {
        return CloseStep::GiveUp;
    }
    if age >= CLOSE_KILL_AFTER_SECONDS {
        return CloseStep::Force;
    }
    if authorized || age >= CLOSE_GRACE_SECONDS {
        return CloseStep::Term;
    }
    CloseStep::Wait
}

/// Records a deliberate close: pending only while a process is resident, with its request time.
fn request_close(profile: &mut StoredProfile, now: f64) {
    profile.close_pending = profile.pid.is_some();
    profile.close_requested_at = profile.close_pending.then_some(now);
}

fn clear_close(profile: &mut StoredProfile) {
    profile.close_pending = false;
    profile.close_requested_at = None;
}

/// Force close is blocked only by explicit paid work, never by an unreachable or unpaired
/// Gateway. Ownership is still checked first.
fn force_close_action(owned: bool, paid_work: Option<String>) -> Result<(), String> {
    if !owned {
        return Err(
            "The recorded Chrome process could not be verified as Relay's own; it was not stopped."
                .into(),
        );
    }
    match paid_work {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// Explicit active or uncertain paid work is the only thing that blocks force close.
fn paid_work_block(profile: &GatewayProfile) -> Option<String> {
    let mut readings = authority()?.read(std::slice::from_ref(profile));
    let activity = readings.remove(&profile.id)?.activity?;
    // Only an explicit current generation blocks a close. "Uncertain" or a stale reading is
    // exactly what used to leave a close waiting forever.
    (activity.to_ascii_lowercase() == "generating").then(|| {
        "Gateway reports an image generating for this account; Relay will close as soon as it finishes.".to_string()
    })
}

/// What happens to a Chrome process Relay started when Relay is quitting.
#[derive(Debug, PartialEq)]
pub(crate) enum ExitAction {
    Stop,
    Leave(String),
}

/// A busy profile is left alone: killing it can interrupt paid generation or a half-finished
/// sign-in, and an orphan we can name is a smaller failure than a browser taken from under
/// someone's hands.
fn exit_action(owned_process: bool, paid: Option<String>) -> ExitAction {
    match (owned_process, paid) {
        (false, _) => {
            ExitAction::Leave("the recorded process could not be verified as Relay's own".into())
        }
        (true, Some(reason)) => ExitAction::Leave(reason),
        (true, None) => ExitAction::Stop,
    }
}

fn lifecycle_log(shared: &Shared, line: &str) {
    let Some(dir) = shared.state_path.parent() else {
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("lifecycle.log"))
    {
        let _ = std::io::Write::write_all(&mut file, format!("{stamp} {line}\n").as_bytes());
    }
}

/// Quit-time cleanup: stop the Chrome processes Relay started that have no active or uncertain
/// paid work, and name the ones left running so the next launch is not surprised by them.
pub(crate) fn shutdown(manager: &BrowserManager) {
    let shared = &manager.shared;
    let Ok(mut children) = shared.children.lock() else {
        return;
    };
    if children.is_empty() {
        return;
    }
    let profiles: Vec<(Option<u32>, GatewayProfile)> = {
        let Ok(guard) = locked(shared) else { return };
        let Some(stored) = guard.stored.clone() else {
            return;
        };
        let pids: HashMap<String, Option<u32>> = stored
            .profiles
            .iter()
            .map(|profile| (profile.id.clone(), profile.pid))
            .collect();
        gateway_profiles(&stored)
            .into_iter()
            .map(|view| (pids.get(&view.id).copied().flatten(), view))
            .collect()
    };
    let mut stopping = Vec::new();
    for pid in children.keys().copied().collect::<Vec<_>>() {
        let profile = profiles.iter().find(|(recorded, _)| *recorded == Some(pid));
        let paid = profile.and_then(|(_, view)| paid_work_block(view));
        match exit_action(profile.is_some(), paid) {
            ExitAction::Stop => {
                let _ = terminate(pid);
                stopping.push(pid);
                lifecycle_log(
                    shared,
                    &format!("quit: stopped Chrome pid {pid} (no active paid work)"),
                );
            }
            ExitAction::Leave(reason) => {
                lifecycle_log(
                    shared,
                    &format!("quit: left Chrome pid {pid} running — {reason}"),
                );
            }
        }
    }
    for pid in stopping {
        children.remove(&pid);
    }
}

/// Signals the verified pid, or its process group when the pid leads that group, so
/// Chrome's helpers cannot respawn. A pid that is not a group leader is signalled alone.
fn signal_process(pid: u32, signal: libc::c_int) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    unsafe {
        let pgid = libc::getpgid(pid as libc::pid_t);
        if pgid == pid as libc::pid_t && pgid > 1 {
            return libc::kill(-pgid, signal) == 0;
        }
        return libc::kill(pid as libc::pid_t, signal) == 0;
    }
    #[cfg(not(unix))]
    {
        let _ = signal;
        false
    }
}

fn terminate(pid: u32) -> Result<(), String> {
    if pid == 0 {
        return Err("Managed Chrome process identity is incomplete; it was not stopped.".into());
    }
    if signal_process(pid, libc::SIGTERM) {
        Ok(())
    } else {
        Err("Chrome did not accept the close request; Relay will retry, then force it.".into())
    }
}

/// Explicit owner force close. Targets only the verified pid; work is never replayed.
fn force_terminate(pid: u32) -> Result<(), String> {
    if pid == 0 {
        return Err("Managed Chrome process identity is incomplete; it was not stopped.".into());
    }
    if signal_process(pid, libc::SIGKILL) {
        Ok(())
    } else {
        Err("Chrome could not be force closed; it was not stopped.".into())
    }
}

fn exit_message(attempts: u32) -> String {
    if attempts >= MAX_OPEN_ATTEMPTS {
        "Chrome exited repeatedly; open this profile again deliberately.".into()
    } else {
        "Chrome exited unexpectedly; Relay will reopen it when measured headroom allows.".into()
    }
}

// ---------------------------------------------------------------------------
// Measured capacity
// ---------------------------------------------------------------------------

struct Admission {
    max_active: Option<u32>,
    available_mb: Option<u64>,
    reserve_mb: u64,
    budget_mb: Option<u64>,
    used_mb: Option<u64>,
    per_profile_mb: Option<u64>,
}

/// Headroom after the reserve, and inside the budget when one is set: the number the person is
/// actually asking about when they ask "how much room is there".
fn admission_room_mb(admission: &Admission) -> Option<u64> {
    let mut room = admission.available_mb?.saturating_sub(admission.reserve_mb);
    if let (Some(budget), Some(used)) = (admission.budget_mb, admission.used_mb) {
        room = room.min(budget.saturating_sub(used));
    }
    Some(room)
}

fn admission_reason(admission: &Admission, resident: u32) -> Result<(), String> {
    if let Some(max) = admission.max_active {
        if resident >= max {
            return Err(format!(
                "Waiting for a free resident slot ({resident}/{max} open)."
            ));
        }
    }
    let Some(available) = admission.available_mb else {
        return Err("Available memory cannot be measured, so no profile was started.".into());
    };
    let Some(used) = admission.used_mb else {
        return Err("Process memory cannot be measured, so no profile was started.".into());
    };
    let mut room = available.saturating_sub(admission.reserve_mb);
    if let Some(budget) = admission.budget_mb {
        if used >= budget {
            return Err("Relay's memory budget is full.".into());
        }
        room = room.min(budget - used);
    }
    match admission.per_profile_mb {
        Some(estimate) if room < estimate => Err(format!(
            "Waiting for measured memory headroom: {room} MB free for Relay, {estimate} MB needed."
        )),
        Some(_) => Ok(()),
        None if room == 0 => Err("Waiting for memory headroom above the reserve.".into()),
        // No profile has been measured yet: one probe is admitted, then its measurement governs.
        None => Ok(()),
    }
}

#[derive(Clone, Default)]
struct Measurement {
    physical_mb: Option<u64>,
    available_mb: Option<u64>,
    used_mb: Option<u64>,
    per_profile_mb: Option<u64>,
    profile_mb: HashMap<String, u64>,
    rows: HashMap<u32, ProcessRow>,
    alive: HashSet<String>,
    processes_ok: bool,
}

#[derive(Clone)]
struct ProcessRow {
    ppid: u32,
    rss_kb: u64,
    started: String,
    comm: String,
}

#[derive(Default)]
struct ProcessTable {
    rows: HashMap<u32, ProcessRow>,
    children: HashMap<u32, Vec<u32>>,
}

fn measure(stored: &Stored, chrome: Option<&Path>) -> Measurement {
    let physical_mb = Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map(|bytes| bytes / (1024 * 1024));
    let available_mb = Command::new("/usr/bin/vm_stat")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| parse_vm_stat(&String::from_utf8_lossy(&output.stdout)));
    let table = process_table();
    let processes_ok = table.is_ok();
    let table = table.unwrap_or_default();
    let mut alive = HashSet::new();
    let mut profile_mb = HashMap::new();
    let mut used = 0u64;
    for profile in &stored.profiles {
        let Some(pid) = profile.pid else { continue };
        let Some(row) = table.rows.get(&pid) else {
            continue;
        };
        if !owned_process(row, profile, chrome) {
            continue;
        }
        alive.insert(profile.id.clone());
        let mb = subtree_mb(&table, pid);
        profile_mb.insert(profile.id.clone(), mb);
        used = used.saturating_add(mb);
    }
    let per_profile_mb = if alive.is_empty() {
        None
    } else {
        Some(used / alive.len() as u64)
    };
    Measurement {
        physical_mb,
        available_mb,
        used_mb: processes_ok.then_some(used),
        per_profile_mb,
        profile_mb,
        rows: table.rows,
        alive,
        processes_ok,
    }
}

fn parse_vm_stat(text: &str) -> Option<u64> {
    let page_size = text
        .lines()
        .next()?
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    let mut pages = 0u64;
    let mut found = false;
    for line in text.lines() {
        for key in ["Pages free:", "Pages inactive:", "Pages speculative:"] {
            if let Some(value) = line.strip_prefix(key) {
                if let Ok(value) = value.trim().trim_end_matches('.').parse::<u64>() {
                    pages = pages.saturating_add(value);
                    found = true;
                }
            }
        }
    }
    if !found {
        return None;
    }
    Some(pages.saturating_mul(page_size) / (1024 * 1024))
}

fn process_table() -> Result<ProcessTable, String> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,rss=,lstart=,comm="])
        .output()
        .map_err(|_| "Process table is unavailable.".to_string())?;
    if !output.status.success() {
        return Err("Process table is unavailable.".into());
    }
    Ok(parse_ps(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_ps(text: &str) -> ProcessTable {
    let mut rows = HashMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 9 {
            continue;
        }
        let (Ok(pid), Ok(ppid), Ok(rss_kb)) = (
            fields[0].parse::<u32>(),
            fields[1].parse::<u32>(),
            fields[2].parse::<u64>(),
        ) else {
            continue;
        };
        rows.insert(
            pid,
            ProcessRow {
                ppid,
                rss_kb,
                started: fields[3..8].join(" "),
                comm: fields[8..].join(" "),
            },
        );
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, row) in &rows {
        children.entry(row.ppid).or_default().push(*pid);
    }
    ProcessTable { rows, children }
}

fn subtree_mb(table: &ProcessTable, root: u32) -> u64 {
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    let mut rss_kb = 0u64;
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if let Some(row) = table.rows.get(&pid) {
            rss_kb = rss_kb.saturating_add(row.rss_kb);
        }
        if let Some(children) = table.children.get(&pid) {
            stack.extend(children.iter().copied());
        }
    }
    rss_kb / 1024
}

/// Why a recorded pid may or may not be Relay's own Chrome. The recorded launch time is the only
/// identity proof; a matching pid alone is never enough because pids are reused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ownership {
    Verified,
    Reused,
    Unverified,
}

fn ownership(row: &ProcessRow, profile: &StoredProfile, chrome: Option<&Path>) -> Ownership {
    let expected = profile
        .binary
        .clone()
        .or_else(|| chrome.map(|path| path.to_string_lossy().into_owned()));
    if expected.as_deref() != Some(row.comm.as_str()) {
        return Ownership::Reused;
    }
    match profile.pid_started.as_deref() {
        Some(started) if started == row.started => Ownership::Verified,
        Some(_) => Ownership::Reused,
        None => Ownership::Unverified,
    }
}

fn owned_process(row: &ProcessRow, profile: &StoredProfile, chrome: Option<&Path>) -> bool {
    ownership(row, profile, chrome) == Ownership::Verified
}

fn forget_process(profile: &mut StoredProfile) {
    profile.pid = None;
    profile.pid_started = None;
    profile.binary = None;
}

/// Builds a clean Chrome command with only `--user-data-dir` and zero debugging flags.
fn signin_command(chrome: &Path, directory: &Path) -> Command {
    let mut command = Command::new(chrome);
    command.arg(user_data_arg(directory));
    own_process_group(&mut command);
    command
}

/// Launches Chrome cleanly with zero debugging flags and no control pipe for Google Sign-In.
fn launch_signin(shared: &Shared, profile: &mut StoredProfile, chrome: &Path) -> Result<(), String> {
    let directory = profile_dir(shared, &profile.id)?;
    let mut command = signin_command(chrome, &directory);
    let child = command
        .spawn()
        .map_err(|_| "Could not start Google Chrome for this profile.".to_string())?;
    shared
        .prepared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&profile.id);
    let pid = child.id();
    let binary = chrome.to_string_lossy().into_owned();
    profile.pid = Some(pid);
    profile.binary = Some(binary.clone());
    {
        let mut children = shared
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        children.insert(pid, SpawnLease { child, devtools: None });
    }
    profile.pid_started = capture_identity(shared, pid, &binary);
    profile.signin_opened = true;
    Ok(())
}

fn launch(shared: &Shared, profile: &mut StoredProfile, chrome: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let directory = profile_dir(shared, &profile.id)?;
    let (extension_directories, mut problems) = super::extensions::loadable_extensions(&shared.app);
    let mut command = Command::new(chrome);
    command.arg(user_data_arg(&directory));
    own_process_group(&mut command);
    // Chrome 158 purges CDP-loaded unpacked extensions across restarts without
    // --enable-unsafe-extension-debugging, so worker profiles retain their control pipe for
    // the lifetime of the browser process.
    let mut devtools = None;
    if !extension_directories.is_empty() {
        match super::devtools::attach(&mut command) {
            Ok(attached) => devtools = Some(attached),
            Err(error) => problems.push(error),
        }
    }
    let child = command
        .spawn()
        .map_err(|_| "Could not start Google Chrome for this profile.".to_string())?;
    let mut seeding = Vec::new();
    if let Some(attached) = devtools.as_mut() {
        attached.spawned();
        let (load_problems, loaded) = attached.load_unpacked(&extension_directories);
        problems.extend(load_problems);
        let registered: Vec<LoadedExtension> = attached
            .extensions()
            .unwrap_or_default()
            .iter()
            .filter_map(loaded_from_registry)
            .collect();
        profile.prepared_extensions = registered.clone();
        shared
            .prepared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(profile.id.clone(), registered);
        let origin = profile
            .binding_origin
            .clone()
            .or_else(|| gateway_origin(&shared.app));
        let machine = super::pairing::read_endpoint()
            .ok()
            .flatten()
            .map(|endpoint| endpoint.machine_id)
            .unwrap_or_default();
        match origin {
            Some(origin) => {
                profile.prepared = Some(prepared_fingerprint(&extension_directories, &origin, &machine));
                if let Some((_, unified_extension_id)) = loaded
                    .iter()
                    .find(|(folder, _)| super::seeding::kind_for_dir(folder) == Some("unified"))
                {
                    let bound = profile
                        .unified_worker_id
                        .clone()
                        .filter(|value| !value.is_empty())
                        .or_else(|| {
                            let has_legacy = profile
                                .image_worker_id
                                .as_deref()
                                .is_some_and(|value| !value.is_empty())
                                || profile
                                    .video_worker_id
                                    .as_deref()
                                    .is_some_and(|value| !value.is_empty())
                                || profile
                                    .audio_worker_id
                                    .as_deref()
                                    .is_some_and(|value| !value.is_empty());
                            has_legacy.then(|| {
                                super::seeding::stored("unified")
                                    .map(|(worker_id, _)| worker_id)
                                    .or_else(|| profile.image_worker_id.clone())
                                    .or_else(|| profile.video_worker_id.clone())
                                    .unwrap_or_else(|| "story-studio-1".to_string())
                            })
                        })
                        .filter(|value| !value.is_empty());
                    if let Some(bound) = bound {
                        let (seeded, line, readiness) = super::seeding::seed_via_worker(
                            attached,
                            "unified",
                            unified_extension_id,
                            Some(&bound),
                            &origin,
                            &machine,
                        );
                        if !seeded {
                            problems.push(line.clone());
                        }
                        seeding.push(match readiness {
                            Some(reason) => format!("{line} · {reason}"),
                            None => line,
                        });
                    } else {
                        seeding.push(
                            "Story Studio: not seeded — no worker id is bound to this account"
                                .to_string(),
                        );
                    }
                } else {
                    for (kind, bound) in [
                        ("image", profile.image_worker_id.as_deref()),
                        ("video", profile.video_worker_id.as_deref()),
                        ("audio", profile.audio_worker_id.as_deref()),
                    ] {
                        let Some(bound) = bound.filter(|value| !value.is_empty()) else { continue };
                        let Some((_, extension_id)) = loaded
                            .iter()
                            .find(|(folder, _)| super::seeding::kind_for_dir(folder) == Some(kind))
                        else {
                            problems.push(format!("{kind}: not loaded in this browser"));
                            continue;
                        };
                        let (seeded, line, readiness) =
                            super::seeding::seed_via_worker(attached, kind, extension_id, Some(bound), &origin, &machine);
                        if !seeded {
                            problems.push(line.clone());
                        }
                        seeding.push(match readiness {
                            Some(reason) => format!("{line} · {reason}"),
                            None => line,
                        });
                    }
                }
            }
            None => {
                profile.prepared = None;
                problems.push("extensions were not seeded — Relay has no Gateway address yet".to_string());
            }
        }
    }
    let pid = child.id();
    let binary = chrome.to_string_lossy().into_owned();
    profile.pid = Some(pid);
    profile.binary = Some(binary.clone());
    {
        // Retain the spawn lease before any lookup. While this Child is alive, the pid cannot be
        // reused, so its start time is provably the process we just started.
        let mut children = shared
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        children.insert(pid, SpawnLease { child, devtools });
    }
    profile.pid_started = capture_identity(shared, pid, &binary);
    Ok((problems, seeding))
}

/// Its own group: helpers live with the browser, and Relay signals only this pid's group.
fn own_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
}

/// What preparation would install and seed today. A change here re-prepares the profile; nothing
/// else does.
fn prepared_fingerprint(directories: &[PathBuf], origin: &str, machine: &str) -> String {
    let mut hasher = Sha256::new();
    let mut paths: Vec<&PathBuf> = directories.iter().collect();
    paths.sort();
    for path in paths {
        hasher.update(path.to_string_lossy().as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(origin.as_bytes());
    hasher.update(b"\n");
    hasher.update(machine.as_bytes());
    hasher.update(b"\n");
    hasher.update(super::seeding::credentials_digest().as_bytes());
    format!("{:x}", hasher.finalize())
}

fn loaded_from_registry(value: &serde_json::Value) -> Option<LoadedExtension> {
    Some(LoadedExtension {
        id: value.get("id")?.as_str()?.to_string(),
        name: value.get("name")?.as_str()?.to_string(),
        version: value.get("version")?.as_str()?.to_string(),
        path: value.get("path")?.as_str()?.to_string(),
        enabled: value.get("enabled").and_then(|enabled| enabled.as_bool()).unwrap_or(false),
    })
}

/// Exact start time of the retained spawn, confirmed by the live Child and our binary. A failed
/// capture is retried on each reconcile while the lease is alive, so a ps miss cannot strand it.
fn leased_identity(shared: &Shared, pid: u32, binary: &str) -> Option<String> {
    let mut children = shared
        .children
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let alive = match children.get_mut(&pid) {
        Some(lease) => lease.child.try_wait().is_ok_and(|status| status.is_none()),
        None => return None,
    };
    if !alive {
        // Reap the exited child and drop the lease; no start time can be adopted afterwards.
        children.remove(&pid);
        return None;
    }
    let table = process_table().ok()?;
    let row = table.rows.get(&pid)?;
    (row.comm == binary).then(|| row.started.clone())
}

fn capture_identity(shared: &Shared, pid: u32, binary: &str) -> Option<String> {
    for _ in 0..10 {
        if let Some(started) = leased_identity(shared, pid, binary) {
            return Some(started);
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

/// True only while the retained spawn lease for this exact pid is still running.
fn leased_running(shared: &Shared, pid: u32) -> bool {
    let mut children = shared
        .children
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let alive = match children.get_mut(&pid) {
        Some(lease) => lease.child.try_wait().is_ok_and(|status| status.is_none()),
        None => return false,
    };
    if !alive {
        children.remove(&pid);
    }
    alive
}

fn pid_running(shared: &Shared, pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if leased_running(shared, pid) {
        return true;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Args are exactly Chrome's own user-data-dir selection; no credential or security flag is ever
/// added.
fn user_data_arg(directory: &Path) -> String {
    format!("--user-data-dir={}", directory.display())
}

/// Focus the exact running profile by activating its own process through AppKit. This cannot
/// launch Chrome: a gone process returns None. No Apple Events or privacy prompt is involved.
#[cfg(target_os = "macos")]
fn show(pid: u32) -> Result<(), String> {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    let application = NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32)
        .ok_or(
            "Chrome is no longer running for this profile; nothing was activated.".to_string(),
        )?;
    if application.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows) {
        Ok(())
    } else {
        Err("macOS did not activate this Chrome profile; open it from Chrome.".into())
    }
}

#[cfg(not(target_os = "macos"))]
fn show(_pid: u32) -> Result<(), String> {
    Err("Showing a managed Chrome profile is available only on macOS.".into())
}

fn profile_dir(shared: &Shared, id: &str) -> Result<PathBuf, String> {
    ensure_plain_directory(&shared.profiles_dir)?;
    let directory = shared.profiles_dir.join(id);
    ensure_plain_directory(&directory)?;
    Ok(directory)
}

fn ensure_plain_directory(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.file_type().is_symlink() || !info.is_dir() => Err(
            "Relay's browser profile folder is not a plain directory; it was not changed.".into(),
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir_all(path)
            .map_err(|_| "Could not create Relay's browser profile folder.".into()),
        Err(_) => {
            Err("Relay's browser profile folder could not be read; it was not changed.".into())
        }
    }
}

fn chrome_binary() -> Option<PathBuf> {
    let relative = Path::new("Google Chrome.app/Contents/MacOS/Google Chrome");
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    for root in roots {
        let candidate = root.join(relative);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // Spotlight supplements the standard folders, matching the existing browser detection.
    let output = Command::new("/usr/bin/mdfind")
        .arg("kMDItemCFBundleIdentifier == 'com.google.Chrome'")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| Path::new(line).join("Contents/MacOS/Google Chrome"))
        .find(|path| path.is_file())
}

// ---------------------------------------------------------------------------
// State validation and persistence
// ---------------------------------------------------------------------------

fn default_worker_id_from_used(label: &str, number: u32, used: &[String]) -> String {
    let stem = label.split('@').next().unwrap_or(label).trim().to_ascii_lowercase();
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() {
        format!("account-{number}")
    } else {
        trimmed.to_string()
    };
    let taken = |candidate: &str| used.iter().any(|u| u.eq_ignore_ascii_case(candidate));
    if !taken(&base) {
        return base;
    }
    let with_num = format!("{base}-{number}");
    if !taken(&with_num) {
        return with_num;
    }
    let mut suffix = 2u32;
    loop {
        let candidate = format!("{base}-{number}-{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn default_worker_id(label: &str, number: u32, existing: &[StoredProfile]) -> String {
    let used: Vec<String> = existing
        .iter()
        .filter_map(|p| p.unified_worker_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    default_worker_id_from_used(label, number, &used)
}

fn append_profile(stored: &mut Stored, raw_label: &str) -> Result<String, String> {
    let label = validate_label(raw_label)?;
    let number = stored.next_number;
    stored.next_number = stored
        .next_number
        .checked_add(1)
        .ok_or("No more stable browser profile numbers are available.")?;
    let id = new_id(&stored.profiles, number);
    let worker_id = default_worker_id(&label, number, &stored.profiles);
    stored.profiles.push(StoredProfile {
        id: id.clone(),
        number,
        label,
        enabled: true,
        desired_open: false,
        image_worker_id: None,
        video_worker_id: None,
        audio_worker_id: None,
        unified_worker_id: Some(worker_id),
        binding_origin: None,
        unified_worker_generation: None,
        image_worker_generation: None,
        video_worker_generation: None,
        pid: None,
        pid_started: None,
        binary: None,
        close_pending: false,
        close_requested_at: None,
        open_failures: 0,
        prepared: None,
        prepared_extensions: Vec::new(),
        signin_opened: false,
    });
    Ok(id)
}

fn new_id(existing: &[StoredProfile], number: u32) -> String {
    let mut counter = 0u64;
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let seed = format!("{nanos}:{}:{number}:{counter}", std::process::id());
        let digest = format!("{:x}", Sha256::digest(seed.as_bytes()));
        let id = digest[..24].to_string();
        if !existing.iter().any(|profile| profile.id == id) {
            return id;
        }
        counter = counter.saturating_add(1);
    }
}

fn validate_label(value: &str) -> Result<String, String> {
    let label = value.trim();
    if label.is_empty() || label.chars().count() > PROFILE_LABEL_LIMIT {
        return Err(format!(
            "Use a profile label of 1 to {PROFILE_LABEL_LIMIT} characters."
        ));
    }
    if label.chars().any(char::is_control) {
        return Err("Profile labels cannot contain control characters.".into());
    }
    Ok(label.to_string())
}

fn normalize_worker(value: String) -> Result<Option<String>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    validate_worker(Some(value))?;
    Ok(Some(value.to_string()))
}

/// A resident or closing profile may keep its recorded binding or fill a missing one; it may not
/// swap or clear a recorded binding while its Chrome process could still hold a job.
fn updated_binding(
    current: &Option<String>,
    next: Option<String>,
    frozen: bool,
) -> Result<Option<String>, String> {
    if frozen && current.is_some() && *current != next {
        return Err(
            "Worker bindings stay fixed while this Chrome profile is open or closing.".into(),
        );
    }
    Ok(next)
}

fn validate_worker(value: Option<&str>) -> Result<(), String> {
    let Some(value) = value else { return Ok(()) };
    if value.is_empty() || value.chars().count() > WORKER_ID_LIMIT {
        return Err(format!(
            "Worker identifiers must be 1 to {WORKER_ID_LIMIT} characters."
        ));
    }
    if value.chars().any(char::is_control) {
        return Err("Worker identifiers cannot contain control characters.".into());
    }
    Ok(())
}

fn validate_generation(value: Option<&str>) -> Result<(), String> {
    let Some(value) = value else { return Ok(()) };
    if value.is_empty() || value.chars().count() > WORKER_ID_LIMIT {
        return Err(
            "Saved worker credential generations are invalid; the file was not changed.".into(),
        );
    }
    if value.chars().any(char::is_control) {
        return Err(
            "Saved worker credential generations cannot contain control characters.".into(),
        );
    }
    Ok(())
}

/// The binding origin is the already-normalized saved Gateway origin: scheme, host, optional
/// port, and no path, credentials, query or fragment.
fn validate_binding_origin(value: &str) -> Result<(), String> {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"));
    let valid = rest.is_some_and(|rest| {
        !rest.is_empty()
            && !rest
                .chars()
                .any(|c| matches!(c, '/' | '?' | '#' | '@') || c.is_control() || c.is_whitespace())
    });
    if !valid || value != value.trim() {
        return Err("A saved worker binding origin is invalid; the file was not changed.".into());
    }
    Ok(())
}

fn validate_state(stored: &Stored) -> Result<(), String> {
    if stored.schema != STATE_SCHEMA {
        return Err(
            "Saved browser profile state uses an unsupported version; it was not changed.".into(),
        );
    }
    let mut ids = HashSet::new();
    let mut numbers = HashSet::new();
    let mut highest = 0u32;
    for profile in &stored.profiles {
        if profile.id.len() != 24
            || !profile.id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !ids.insert(profile.id.clone())
        {
            return Err(
                "A saved browser profile identifier is invalid; the file was not changed.".into(),
            );
        }
        if profile.number == 0 || !numbers.insert(profile.number) {
            return Err(
                "Saved browser profile numbers are invalid; the file was not changed.".into(),
            );
        }
        highest = highest.max(profile.number);
        validate_label(&profile.label)?;
        validate_worker(profile.unified_worker_id.as_deref())?;
        validate_worker(profile.image_worker_id.as_deref())?;
        validate_worker(profile.video_worker_id.as_deref())?;
        validate_worker(profile.audio_worker_id.as_deref())?;
        validate_generation(profile.unified_worker_generation.as_deref())?;
        validate_generation(profile.image_worker_generation.as_deref())?;
        validate_generation(profile.video_worker_generation.as_deref())?;
        let unified = profile
            .unified_worker_id
            .as_deref()
            .filter(|id| !id.is_empty());
        let image = profile
            .image_worker_id
            .as_deref()
            .filter(|id| !id.is_empty());
        let video = profile
            .video_worker_id
            .as_deref()
            .filter(|id| !id.is_empty());
        match (
            &profile.binding_origin,
            &profile.unified_worker_generation,
            &profile.image_worker_generation,
            &profile.video_worker_generation,
        ) {
            (None, None, None, None) => {}
            (Some(origin), unified_gen, image_gen, video_gen) => {
                validate_binding_origin(origin)?;
                if unified_gen.is_some() && unified.is_none() {
                    return Err(
                        "A saved unified worker binding is missing its worker identifier; the file was not changed."
                            .into(),
                    );
                }
                if image_gen.is_some() && image.is_none() {
                    return Err(
                        "A saved image worker binding is missing its worker identifier; the file was not changed."
                            .into(),
                    );
                }
                if video_gen.is_some() && video.is_none() {
                    return Err(
                        "A saved video worker binding is missing its worker identifier; the file was not changed."
                            .into(),
                    );
                }
                let has_unified = unified.is_some() && unified_gen.is_some();
                let has_legacy_pair =
                    image.is_some() && video.is_some() && image_gen.is_some() && video_gen.is_some();
                if !has_unified && !has_legacy_pair {
                    return Err(
                        "A saved worker credential-generation mapping is incomplete; the file was not changed."
                            .into(),
                    );
                }
                if !has_unified && image == video {
                    return Err(
                        "A saved worker binding needs distinct image and video workers; the file was not changed."
                            .into(),
                    );
                }
                if has_unified
                    && ((image.is_some() && image == unified)
                        || (video.is_some() && video == unified)
                        || (image.is_some() && image == video))
                {
                    return Err(
                        "A saved worker binding needs distinct workers; the file was not changed."
                            .into(),
                    );
                }
                if has_unified && (image_gen.is_some() != video_gen.is_some()) {
                    return Err(
                        "A saved worker credential-generation mapping is incomplete; the file was not changed."
                            .into(),
                    );
                }
            }
            _ => {
                return Err(
                    "A saved worker credential-generation mapping is incomplete; the file was not changed."
                        .into(),
                );
            }
        }
        if profile.pid == Some(0) {
            return Err(
                "A saved browser process identifier is invalid; the file was not changed.".into(),
            );
        }
        if profile
            .prepared
            .as_deref()
            .is_some_and(|value| value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err(
                "A saved extension-preparation fingerprint is invalid; the file was not changed.".into(),
            );
        }
        if profile.prepared_extensions.len() > 16
            || profile.prepared_extensions.iter().any(|entry| {
                entry.id.len() > 64
                    || entry.name.len() > 200
                    || entry.version.len() > 32
                    || entry.path.len() > 4096
            })
        {
            return Err(
                "Saved extension registry data is invalid; the file was not changed.".into(),
            );
        }
    }
    if stored.next_number == 0 || stored.next_number <= highest {
        return Err("Saved browser profile numbering is invalid; the file was not changed.".into());
    }
    let pause = &stored.settings;
    if !pause.pause_min_seconds.is_finite()
        || !pause.pause_max_seconds.is_finite()
        || pause.pause_min_seconds < 0.0
        || pause.pause_max_seconds < 0.0
        || pause.pause_min_seconds > pause.pause_max_seconds
    {
        return Err("Saved pause range is invalid; the file was not changed.".into());
    }
    Ok(())
}

fn parse_state(bytes: &[u8]) -> Result<Stored, String> {
    let mut stored: Stored = serde_json::from_slice(bytes).map_err(|_| {
        "Saved browser profiles are unreadable. The file has not been reset.".to_string()
    })?;
    validate_state(&stored)?;
    // A locally disabled profile may never carry open intent, including from older or hand-edited
    // state. Normalize it off in memory; the retained profile is persisted on the next save.
    for profile in &mut stored.profiles {
        if !profile.enabled {
            profile.desired_open = false;
        }
    }
    Ok(stored)
}

fn load_state(path: &Path) -> Result<Option<Stored>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(parse_state(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(
            "Saved browser profiles could not be read. Existing choices have not been reset."
                .into(),
        ),
    }
}

fn save_state(path: &Path, stored: &Stored) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Relay's settings folder is unavailable.")?;
    fs::create_dir_all(parent).map_err(|_| "Could not create Relay's settings folder.")?;
    let bytes = serde_json::to_vec_pretty(stored)
        .map_err(|_| "Could not encode browser profile settings.")?;
    let temporary = path.with_extension("pending");
    fs::write(&temporary, bytes).map_err(|_| {
        "Could not save browser profile settings; existing choices are retained.".to_string()
    })?;
    fs::rename(&temporary, path).map_err(|_| {
        "Could not replace browser profile settings; existing choices are retained.".to_string()
    })
}

#[cfg(test)]
mod exit_tests {
    use super::{exit_action, ExitAction};

    #[test]
    fn quit_stops_an_idle_owned_browser_and_leaves_a_busy_one() {
        // Idle and provably ours: stopped.
        assert_eq!(exit_action(true, None), ExitAction::Stop);
        // Active or uncertain paid work: left running, with the reason recorded.
        match exit_action(
            true,
            Some("Gateway reports active or uncertain work".into()),
        ) {
            ExitAction::Leave(reason) => assert!(reason.contains("active or uncertain")),
            other => panic!("a busy profile must never be stopped on exit: {other:?}"),
        }
        // Not provably ours: never killed on the strength of a recorded pid.
        match exit_action(false, None) {
            ExitAction::Leave(reason) => assert!(reason.contains("could not be verified")),
            other => panic!("an unverified process must never be stopped: {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> StoredProfile {
        StoredProfile {
            id: "0123456789abcdef01234567".into(),
            number: 1,
            label: "Profile 1".into(),
            enabled: true,
            desired_open: false,
            audio_worker_id: None,
            unified_worker_id: None,
            image_worker_id: Some("image-worker-1".into()),
            video_worker_id: None,
            binding_origin: None,
            unified_worker_generation: None,
            image_worker_generation: None,
            video_worker_generation: None,
            pid: None,
            pid_started: None,
            binary: None,
            close_pending: false,
            close_requested_at: None,
            open_failures: 0,
            prepared: None,
            prepared_extensions: Vec::new(),
            signin_opened: false,
        }
    }

    fn admission() -> Admission {
        Admission {
            max_active: None,
            available_mb: Some(4096),
            reserve_mb: 1024,
            budget_mb: None,
            used_mb: Some(512),
            per_profile_mb: Some(512),
        }
    }

    #[test]
    fn vm_stat_counts_free_inactive_and_speculative_with_page_size() {
        let text = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                    Pages free: 100.\n\
                    Pages inactive: 200.\n\
                    Pages speculative: 50.\n";
        assert_eq!(parse_vm_stat(text), Some(350 * 16384 / (1024 * 1024)));
        assert_eq!(parse_vm_stat("no page statistics here"), None);
    }

    #[test]
    fn ps_parser_keeps_chrome_start_time_and_spaced_command() {
        let text = "   42     1   2048 Wed Nov 11 00:42:11 2026 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome\n\
                       43    42   1024 Wed Nov 11 00:42:12 2026 /Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper (Renderer)\n";
        let table = parse_ps(text);
        let root = table.rows.get(&42).expect("root process");
        assert_eq!(root.started, "Wed Nov 11 00:42:11 2026");
        assert_eq!(
            root.comm,
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        );
        assert!(table.rows[&43u32]
            .comm
            .ends_with("Google Chrome Helper (Renderer)"));
        assert_eq!(subtree_mb(&table, 42), 3);
    }

    #[test]
    fn ownership_requires_exact_binary_and_recorded_start_time() {
        let row = ProcessRow {
            ppid: 1,
            rss_kb: 1024,
            started: "Wed Nov 11 00:42:11 2026".into(),
            comm: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into(),
        };
        let mut profile = sample_profile();
        profile.binary = Some(row.comm.clone());
        profile.pid_started = Some(row.started.clone());
        assert!(owned_process(&row, &profile, None));
        assert_eq!(ownership(&row, &profile, None), Ownership::Verified);

        profile.pid_started = None;
        assert!(
            !owned_process(&row, &profile, None),
            "a missing start time is never adopted as ownership"
        );
        assert_eq!(ownership(&row, &profile, None), Ownership::Unverified);

        profile.pid_started = Some("Thu Nov 12 00:42:11 2026".into());
        assert!(
            !owned_process(&row, &profile, None),
            "a reused pid must not match"
        );
        assert_eq!(ownership(&row, &profile, None), Ownership::Reused);

        profile.pid_started = Some(row.started.clone());
        profile.binary = Some("/Applications/Other.app/Contents/MacOS/Other".into());
        assert!(!owned_process(&row, &profile, None));
        assert_eq!(ownership(&row, &profile, None), Ownership::Reused);
    }

    #[test]
    fn a_close_escalates_on_a_deadline_but_never_through_paid_work() {
        assert_eq!(close_step(0.0, false, true), CloseStep::Term, "a safe close is graceful at once");
        assert_eq!(close_step(0.0, false, false), CloseStep::Wait, "an unacknowledged close waits first");
        assert_eq!(close_step(10.0, false, false), CloseStep::Term, "after the grace it is asked again");
        assert_eq!(close_step(15.0, false, false), CloseStep::Force, "then it is forced");
        assert_eq!(close_step(20.0, false, false), CloseStep::GiveUp, "a survivor is reported, not hidden");
        assert_eq!(close_step(30.0, true, true), CloseStep::Wait, "paid work blocks every escalation");
    }

    #[test]
    fn force_close_requires_verified_ownership_and_only_paid_work_blocks_it() {
        let refusal =
            "The recorded Chrome process could not be verified as Relay's own; it was not stopped.";
        assert_eq!(force_close_action(false, None).unwrap_err(), refusal);
        assert_eq!(
            force_close_action(false, Some("held".into())).unwrap_err(),
            refusal,
            "ownership is checked before paid work"
        );
        assert_eq!(
            force_close_action(true, Some("active work".into())).unwrap_err(),
            "active work"
        );
        assert!(
            force_close_action(true, None).is_ok(),
            "an unreachable Gateway must not block force close"
        );
    }

    #[test]
    fn unbound_profiles_close_locally_and_close_asks_only_bound_workers() {
        let unbound = GatewayProfile {
            id: "one".into(),
            unified_worker_id: None,
            audio_worker_id: None,
            image_worker_id: None,
            video_worker_id: Some(String::new()),
            binding_origin: None,
            unified_worker_generation: None,
            image_worker_generation: None,
            video_worker_generation: None,
        };
        assert!(no_close_workers(&unbound));

        let both = close_bindings(&bound_profile(), "https://gateway.example").unwrap();
        assert_eq!(both.len(), 2);
        let mut only_image = bound_profile();
        only_image.video_worker_id = None;
        let image = close_bindings(&only_image, "https://gateway.example").unwrap();
        assert_eq!(image.len(), 1);
        assert_eq!(image[0].kind, "image");
        assert!(close_bindings(&only_image, "https://other.example").is_err());
    }

    #[test]
    fn close_request_time_follows_close_pending_and_clears_with_it() {
        let mut profile = sample_profile();
        profile.pid = Some(42);
        request_close(&mut profile, 1000.5);
        assert!(profile.close_pending);
        assert_eq!(profile.close_requested_at, Some(1000.5));
        clear_close(&mut profile);
        assert!(!profile.close_pending);
        assert_eq!(profile.close_requested_at, None);

        // No process means nothing to close, so no request time is reported.
        let mut idle = sample_profile();
        request_close(&mut idle, 2000.0);
        assert!(!idle.close_pending);
        assert_eq!(idle.close_requested_at, None);
    }

    #[test]
    fn admission_queues_on_ceiling_budget_unknown_measurement_and_headroom() {
        let mut policy = admission();
        policy.max_active = Some(1);
        assert!(admission_reason(&policy, 1).is_err());

        let mut policy = admission();
        policy.budget_mb = Some(512);
        policy.used_mb = Some(512);
        assert!(admission_reason(&policy, 0).is_err());

        let mut policy = admission();
        policy.available_mb = None;
        assert!(admission_reason(&policy, 0).is_err());

        let mut policy = admission();
        policy.used_mb = None;
        assert!(admission_reason(&policy, 0).is_err());

        let mut policy = admission();
        policy.per_profile_mb = Some(4000);
        policy.available_mb = Some(4500);
        assert!(admission_reason(&policy, 0).is_err());

        assert!(admission_reason(&admission(), 0).is_ok());

        // No measured profile yet: one probe is allowed with any positive headroom.
        let mut policy = admission();
        policy.per_profile_mb = None;
        policy.available_mb = Some(1025);
        policy.reserve_mb = 1024;
        assert!(admission_reason(&policy, 0).is_ok());
        policy.available_mb = Some(1024);
        assert!(admission_reason(&policy, 0).is_err());
    }

    fn queued_profile(number: u32) -> StoredProfile {
        let mut profile = sample_profile();
        profile.id = format!("queued{number:018}");
        profile.number = number;
        profile.label = format!("Profile {number}");
        profile.desired_open = true;
        profile
    }

    #[test]
    fn admission_rotates_to_the_longest_waiting_account_after_a_slot_frees() {
        let profiles: Vec<StoredProfile> = (1..=3).map(queued_profile).collect();
        let mut policy = admission();
        policy.max_active = Some(1);

        let next_admitted = |last: Option<u32>, resident: u32| {
            admission_order(&profiles, last).into_iter().find(|&index| {
                may_start(&profiles[index], false)
                    && admission_reason(&policy, resident).is_ok()
            })
        };

        // Budget admits one at a time: account 1 opens, 2 and 3 queue behind the ceiling.
        let first = next_admitted(None, 0).expect("first account admitted");
        assert_eq!(profiles[first].number, 1);
        let last = Some(profiles[first].number);

        // Ceiling full: no account is admitted while the slot is busy.
        assert!(next_admitted(last, 1).is_none(), "the ceiling holds the queue");

        // One slot frees. The account admitted next is the longest-waiting one, not the
        // same early list-order account as the previous pass.
        let second = next_admitted(last, 0).expect("longest-waiting account admitted");
        assert_ne!(second, first, "the next slot must not go to account 1 again");
        assert_eq!(profiles[second].number, 2, "waiting order, not list order");

        let third = next_admitted(Some(profiles[second].number), 0).expect("next account admitted");
        assert_eq!(profiles[third].number, 3);
    }

    #[test]
    fn a_row_at_the_attempt_cap_is_not_counted_as_waiting() {
        let mut at_cap = sample_profile();
        at_cap.desired_open = true;
        at_cap.open_failures = MAX_OPEN_ATTEMPTS;
        let mut under = sample_profile();
        under.id = "under-cap-000000000000000".into();
        under.desired_open = true;
        under.open_failures = MAX_OPEN_ATTEMPTS - 1;
        assert!(!waiting(&at_cap), "a row at the cap waits for a person to press Open");
        assert!(waiting(&under));
        assert!(!waiting(&sample_profile()), "a closed account is not waiting");
    }

    #[test]
    fn rotation_survives_a_restart_through_the_state_file() {
        let mut stored = Stored::default();
        stored.last_admitted = Some(2);
        let encoded = serde_json::to_vec(&stored).expect("state encodes");
        let reloaded = parse_state(&encoded).expect("state reloads");
        assert_eq!(reloaded.last_admitted, Some(2), "the cursor is on disk, not in memory");
        // A state written before this field existed still loads, at the head of the list.
        let old = r#"{"schema":1,"next_number":1,"profiles":[],"settings":{}}"#;
        assert_eq!(parse_state(old.as_bytes()).expect("old state loads").last_admitted, None);
    }

    fn measured(per_profile_mb: Option<u64>) -> Measurement {
        Measurement {
            physical_mb: Some(8192),
            available_mb: Some(4096),
            used_mb: Some(512),
            per_profile_mb,
            ..Measurement::default()
        }
    }

    #[test]
    fn a_rotation_pass_resumes_after_a_deleted_account_probes_once_and_keeps_a_failed_launch() {
        // The pass itself, not `admission_order`: delete the account admitted last, run out of
        // measurement before a second start, and fail a launch — the wiring is what is proven.
        let mut stored = Stored::default();
        for number in 1..=3 {
            stored.profiles.push(queued_profile(number));
        }
        // One slot: each pass admits one account, so the next pass shows the rotation.
        stored.settings.max_active = Some(1);
        let settings = stored.settings.clone();
        let mut errors = HashMap::new();
        let mut attention = HashSet::new();
        let mut seeding = HashMap::new();
        let mut pass = |settings: &StoredSettings, profiles: &mut [StoredProfile], last: Option<u32>, per: Option<u64>, fail: bool, started: &mut Vec<u32>| {
            admit_pass(
                profiles,
                settings,
                &measured(per),
                last,
                false,
                &mut errors,
                &mut attention,
                &mut seeding,
                |_| {},
                |profile| {
                    if fail {
                        return Err("Chrome exited unexpectedly.".into());
                    }
                    started.push(profile.number);
                    Ok((vec![], vec![]))
                },
            )
        };

        let mut started = Vec::new();
        let first = pass(&settings, &mut stored.profiles, None, Some(512), false, &mut started);
        assert_eq!(started, [1], "nothing admitted before: list order");
        assert_eq!(first.last_admitted, Some(1));

        let second = pass(&settings, &mut stored.profiles, first.last_admitted, Some(512), false, &mut started);
        assert_eq!(started, [1, 2], "rotation continues after the account admitted last");

        // The account admitted last is deleted; the cursor names nobody, so rotation restarts at
        // the head instead of panicking or skipping the pass.
        stored.profiles.retain(|profile| profile.number != second.last_admitted.unwrap_or_default());
        let third = pass(&settings, &mut stored.profiles, second.last_admitted, Some(512), false, &mut started);
        assert_eq!(started, [1, 2, 1], "a deleted cursor resumes at the head");
        assert_eq!(third.last_admitted, Some(1));

        // No footprint measured yet: the pass starts one probe and stops, so the next account is
        // admitted against a real number rather than a guess.
        let mut probe_stored = Stored::default();
        for number in 1..=2 {
            probe_stored.profiles.push(queued_profile(number));
        }
        let mut probe_started = Vec::new();
        let probe = pass(&probe_stored.settings, &mut probe_stored.profiles, None, None, false, &mut probe_started);
        assert_eq!(probe_started, [1], "one probe, then the pass waits for its measurement");
        assert!(probe.launched);

        // A failed launch names itself and leaves the cursor where it was, so the same account is
        // tried again next pass.
        let mut failed_started = Vec::new();
        let failed = pass(&settings, &mut stored.profiles, third.last_admitted, Some(512), true, &mut failed_started);
        assert!(failed_started.is_empty());
        assert_eq!(failed.last_admitted, third.last_admitted);
        assert!(errors.values().any(|error| error.contains("exited unexpectedly")));
    }

    #[test]
    fn new_profiles_keep_stable_ordinals_and_start_disabled_for_opening() {
        let mut stored = Stored::default();
        let first = append_profile(&mut stored, "First").expect("first profile");
        let second = append_profile(&mut stored, "Second").expect("second profile");
        assert_ne!(first, second);
        assert_eq!(stored.profiles[0].number, 1);
        assert_eq!(stored.profiles[1].number, 2);
        assert_eq!(stored.next_number, 3);
        assert!(stored.profiles.iter().all(|profile| profile.enabled));
        assert!(stored
            .profiles
            .iter()
            .all(|profile| !profile.desired_open && !profile.close_pending));
        assert!(validate_state(&stored).is_ok());
    }

    #[test]
    fn unknown_gateway_stays_unknown_and_never_infers_account() {
        let profile = sample_profile();
        let gateway = gateway_snapshot(&profile, None);
        assert_eq!(gateway.connection, "unknown");
        assert_eq!(gateway.sign_in, "unknown");
        assert_eq!(gateway.readiness, "unknown");
        assert_eq!(gateway.activity, "unknown");
        assert!(gateway.account_id.is_none());
        assert!(gateway.credits.is_none());
        assert!(gateway.observed_at.is_none());
        assert_eq!(gateway.image_worker_id.as_deref(), Some("image-worker-1"));
    }

    #[test]
    fn process_state_reports_queue_crash_limits_and_closed_intent() {
        let mut profile = sample_profile();
        profile.desired_open = true;
        assert_eq!(process_state(&profile, false), "queued");
        profile.open_failures = MAX_OPEN_ATTEMPTS;
        assert_eq!(process_state(&profile, false), "error");
        profile.desired_open = false;
        assert_eq!(process_state(&profile, false), "closed");
        profile.pid = Some(42);
        profile.pid_started = Some("Wed Nov 11 00:42:11 2026".into());
        assert_eq!(process_state(&profile, false), "error");
        profile.pid_started = None;
        assert_eq!(process_state(&profile, false), "opening");
        profile.pid_started = Some("Wed Nov 11 00:42:11 2026".into());
        assert_eq!(process_state(&profile, true), "open");
        profile.desired_open = false;
        profile.close_pending = true;
        assert_eq!(process_state(&profile, true), "closing");
    }

    #[test]
    fn hold_closes_the_start_path_and_in_flight_matches_reality() {
        let _guard = crate::maintenance::test_lock();
        let mut queued = sample_profile();
        queued.desired_open = true;
        let mut opening = sample_profile();
        opening.id = "opening-profile-00000000000000".into();
        opening.desired_open = true;
        opening.pid = Some(77);
        opening.pid_started = None;
        let profiles = vec![queued.clone(), opening.clone()];

        assert!(may_start(&queued, false), "the claim path is open before the hold");
        let answer = crate::maintenance::take(Some(0.0), Some(120.0), || {
            Ok(in_flight(&profiles))
        })
        .expect("hold taken");

        assert!(
            !may_start(&queued, crate::maintenance::paused()),
            "with live work queued, the hold claims nothing new"
        );
        assert_eq!(
            answer.in_flight,
            1,
            "in_flight matches the one account actually inside a launch, not the queued one"
        );
        assert!(answer.safe, "both pieces keep an id the next start follows");
        assert_eq!(answer.dispatch_paused_s, 120.0);

        crate::maintenance::release(|| Ok(in_flight(&profiles))).expect("release");
        assert!(
            may_start(&queued, crate::maintenance::paused()),
            "DELETE resumes the claim path at once"
        );
    }

    #[test]
    fn in_flight_at_the_deadline_keeps_a_resumable_id_or_is_named_unsettled() {
        let _guard = crate::maintenance::test_lock();
        // A launch Relay is inside: the state file already carries desired_open, so the next
        // start follows it. Asserted from the row, never from a log line.
        let mut opening = sample_profile();
        opening.desired_open = true;
        opening.pid = Some(77);
        opening.pid_started = None;
        let profiles = vec![opening];
        let work = in_flight(&profiles);
        assert_eq!(work.len(), 1);
        assert!(work[0].resumable, "the persisted desired_open is the id the next start follows");

        let answer = crate::maintenance::take(Some(0.05), Some(120.0), || Ok(in_flight(&profiles)))
            .expect("hold taken");
        assert_eq!(answer.in_flight, 1, "still in flight at the deadline");
        assert_eq!(answer.unsettled, Vec::<String>::new());
        assert!(answer.safe, "nothing a restart would strand is left");

        // Work whose persisted intent is missing: a restart could not follow it, so it must
        // be named rather than reported away.
        let mut stranded = sample_profile();
        stranded.id = "stranded-profile-000000000000".into();
        stranded.desired_open = false;
        stranded.pid = Some(78);
        stranded.pid_started = None;
        let profiles = vec![stranded];
        let work = in_flight(&profiles);
        assert!(!work[0].resumable, "no queued row, no close intent: nothing to follow");
        let answer =
            crate::maintenance::take(Some(0.0), Some(120.0), || Ok(in_flight(&profiles)))
                .expect("hold taken");
        assert_eq!(answer.unsettled, vec!["stranded-profile-000000000000".to_string()]);
        assert!(!answer.safe, "an unsafe answer names what a restart would strand");

        crate::maintenance::release(|| Ok(vec![])).expect("release");
    }

    #[test]
    fn a_queued_profile_is_not_in_flight_and_a_closed_one_is_not_either() {
        let mut queued = sample_profile();
        queued.desired_open = true;
        let closed = sample_profile();
        assert!(in_flight(&[queued, closed]).is_empty(), "queued work stays queued");
    }

    #[test]
    fn corrupt_or_duplicate_state_is_rejected_without_reset() {
        let duplicate = r#"{
            "schema": 1,
            "next_number": 3,
            "profiles": [
                {"id":"0123456789abcdef01234567","number":1,"label":"A","enabled":true,"desired_open":false},
                {"id":"0123456789abcdef01234567","number":2,"label":"B","enabled":true,"desired_open":false}
            ],
            "settings": {}
        }"#;
        assert!(parse_state(duplicate.as_bytes()).is_err());
        assert!(parse_state(b"{not json").is_err());

        let mut stored = Stored::default();
        stored.settings.pause_min_seconds = 20.0;
        stored.settings.pause_max_seconds = 5.0;
        assert!(validate_state(&stored).is_err());
    }

    #[test]
    fn fractional_pause_range_roundtrips_and_keeps_integer_json_readable() {
        let state = r#"{"schema":1,"next_number":1,"profiles":[],"settings":{"pause_min_seconds":1.5,"pause_max_seconds":2.75}}"#;
        let stored = parse_state(state.as_bytes()).expect("fractional state loads");
        assert_eq!(stored.settings.pause_min_seconds, 1.5);
        let saved = serde_json::to_vec(&stored).expect("state encodes");
        let reloaded = parse_state(&saved).expect("state reloads");
        assert_eq!(reloaded.settings.pause_min_seconds, 1.5);
        assert_eq!(reloaded.settings.pause_max_seconds, 2.75);

        let integer = r#"{"schema":1,"next_number":1,"profiles":[],"settings":{"pause_min_seconds":5,"pause_max_seconds":15}}"#;
        let stored = parse_state(integer.as_bytes()).expect("integer state loads");
        assert_eq!(stored.settings.pause_min_seconds, 5.0);
        assert_eq!(stored.settings.pause_max_seconds, 15.0);

        let snapshot = SettingsSnapshot {
            memory_budget_mb: None,
            reserve_mb: 2048,
            max_active: None,
            pause_min_seconds: 1.5,
            pause_max_seconds: 2.75,
        };
        let json = serde_json::to_value(&snapshot).expect("snapshot encodes");
        assert_eq!(json["pause_min_seconds"], 1.5);
        assert_eq!(json["pause_max_seconds"], 2.75);
    }

    #[test]
    fn pause_range_rejects_negative_non_finite_and_inverted_values_but_keeps_zero() {
        let mut stored = Stored::default();
        stored.settings.pause_min_seconds = -0.5;
        stored.settings.pause_max_seconds = 2.0;
        assert!(validate_state(&stored).is_err());

        stored.settings.pause_min_seconds = f64::NAN;
        assert!(validate_state(&stored).is_err());

        stored.settings.pause_min_seconds = 1.5;
        stored.settings.pause_max_seconds = 1.25;
        assert!(validate_state(&stored).is_err());

        stored.settings.pause_max_seconds = 2.75;
        assert!(validate_state(&stored).is_ok());
        stored.settings.pause_min_seconds = 0.0;
        stored.settings.pause_max_seconds = 0.0;
        assert!(
            validate_state(&stored).is_ok(),
            "explicit zero is preserved"
        );
    }

    #[test]
    fn generated_identifier_is_opaque_and_stable_width() {
        let id = new_id(&[], 7);
        assert_eq!(id.len(), 24);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    const NOW: f64 = 1794350060.0;

    fn worker(id: &str) -> serde_json::Value {
        serde_json::json!({
            "worker_id": id,
            "kind": "image",
            "has_live_token": true,
            "control": {"dispatchEnabled": false},
            "state": {
                "connection": "connected",
                "sign_in": "signed_in",
                "readiness": "ready",
                "activity": "idle",
                "observed_at": NOW - 5.0,
                "next_eligible_at": NOW + 30.0
            },
            "receivedAt": NOW - 2.0,
            "fresh": true,
            "held_jobs": [],
            "durableBusy": false,
            "safeToClose": false
        })
    }

    fn account(provider: &str, id: &str, workers: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "provider": provider,
            "account_id": id,
            "balance": {"value": 10.0, "unit": "credits", "source": "gateway", "observed_at": NOW - 5.0},
            "fresh": true,
            "gateway_enabled": true,
            "reserved": 4.0,
            "available": -3.0,
            "workers": workers
        })
    }

    fn manager_view(
        workers: Vec<serde_json::Value>,
        accounts: Vec<serde_json::Value>,
    ) -> manager_gateway::ManagerView {
        serde_json::from_value(serde_json::json!({
            "schema": 1,
            "receivedAt": NOW,
            "maxAgeSeconds": 90.0,
            "workers": workers,
            "accounts": accounts
        }))
        .expect("manager view fixture")
    }

    fn profile(image: Option<&str>, video: Option<&str>) -> GatewayProfile {
        GatewayProfile {
            id: "profile-1".into(),
            unified_worker_id: None,
            audio_worker_id: None,
            image_worker_id: image.map(ToString::to_string),
            video_worker_id: video.map(ToString::to_string),
            binding_origin: None,
            unified_worker_generation: None,
            image_worker_generation: None,
            video_worker_generation: None,
        }
    }

    fn bound_profile() -> GatewayProfile {
        GatewayProfile {
            id: "profile-1".into(),
            unified_worker_id: None,
            audio_worker_id: None,
            image_worker_id: Some("image-1".into()),
            video_worker_id: Some("video-1".into()),
            binding_origin: Some("https://gateway.example".into()),
            unified_worker_generation: None,
            image_worker_generation: Some("gen-image".into()),
            video_worker_generation: Some("gen-video".into()),
        }
    }

    #[test]
    fn manager_view_aggregates_both_workers_and_exposes_gateway_spend_at_root() {
        let view = manager_view(
            vec![worker("image-1"), worker("video-1")],
            vec![account("flow", "account-1", &["image-1", "video-1"])],
        );
        let reading = reading_for_at(&view, &profile(Some("image-1"), Some("video-1")), NOW);
        assert_eq!(reading.connection.as_deref(), Some("connected"));
        assert_eq!(reading.account_id.as_deref(), Some("account-1"));
        assert_eq!(reading.observed_at, Some((NOW - 5.0).to_string()));
        assert_eq!(reading.next_eligible_at, Some((NOW + 30.0).to_string()));
        assert!(!reading.attention);

        let root = gateway_snapshot(&sample_profile(), Some(&reading));
        assert_eq!(root.connection, "connected");
        assert_eq!(root.gateway_enabled, Some(true));
        assert_eq!(root.reserved, Some(4.0));
        assert_eq!(
            root.available,
            Some(-3.0),
            "an observed available deficit stays negative"
        );
        let credits = reading.credits.expect("credits");
        assert_eq!(credits["balance"]["value"], 10.0);
        assert_eq!(credits["gateway_enabled"], true);
    }

    #[test]
    fn stale_or_absent_worker_telemetry_stays_unknown() {
        let mut stale = worker("image-1");
        stale["fresh"] = serde_json::json!(false);
        let view = manager_view(
            vec![stale],
            vec![account("flow", "account-1", &["image-1"])],
        );
        let reading = reading_for_at(&view, &profile(Some("image-1"), None), NOW);
        assert!(reading.connection.is_none(), "stale state is not current");
        assert!(reading.activity.is_none());

        // A two-worker profile cannot claim aggregate state from only one worker.
        let view = manager_view(
            vec![worker("image-1")],
            vec![account("flow", "account-1", &["image-1"])],
        );
        let reading = reading_for_at(&view, &profile(Some("image-1"), Some("video-1")), NOW);
        assert!(reading.connection.is_none());
        assert!(reading.next_eligible_at.is_none());

        // A stale view is entirely unknown, including its accounts.
        let mut view = manager_view(
            vec![worker("image-1")],
            vec![account("flow", "account-1", &["image-1"])],
        );
        view.received_at = NOW - 1000.0;
        let reading = reading_for_at(&view, &profile(Some("image-1"), None), NOW);
        assert!(reading.connection.is_none());
        assert!(reading.account_id.is_none());
        assert!(reading.credits.is_none());

        let unbound = reading_for_at(&view, &profile(None, None), NOW);
        assert!(unbound.account_id.is_none());
        assert!(unbound.credits.is_none());
    }

    #[test]
    fn mismatched_worker_accounts_are_unknown_and_need_attention() {
        let view = manager_view(
            vec![worker("image-1"), worker("video-1")],
            vec![
                account("flow", "account-1", &["image-1"]),
                account("flow", "account-2", &["video-1"]),
            ],
        );
        let reading = reading_for_at(&view, &profile(Some("image-1"), Some("video-1")), NOW);
        assert!(reading.account_id.is_none());
        assert!(reading.credits.is_none());
        assert!(reading.gateway_enabled.is_none());
        assert!(reading.reserved.is_none());
        assert!(reading.available.is_none());
        assert!(
            reading.attention,
            "different accounts must not share credits"
        );
    }

    #[test]
    fn disabled_profile_with_saved_open_intent_loads_closed_and_keeps_its_data() {
        let state = r#"{
            "schema": 1,
            "next_number": 2,
            "profiles": [
                {"id":"0123456789abcdef01234567","number":1,"label":"A","enabled":false,"desired_open":true}
            ],
            "settings": {}
        }"#;
        let stored = parse_state(state.as_bytes()).expect("state loads");
        assert!(!stored.profiles[0].desired_open);
        assert_eq!(stored.profiles[0].label, "A");
        assert_eq!(stored.profiles[0].number, 1);
    }

    #[test]
    fn worker_bindings_freeze_only_for_a_resident_or_closing_profile() {
        let recorded = Some("worker-a".to_string());
        assert!(updated_binding(&recorded, Some("worker-b".into()), true).is_err());
        assert!(updated_binding(&recorded, None, true).is_err());
        assert_eq!(
            updated_binding(&recorded, recorded.clone(), true).unwrap(),
            recorded
        );
        // A missing initial binding may still be filled so a close is not deadlocked.
        assert_eq!(
            updated_binding(&None, Some("worker-a".into()), true).unwrap(),
            Some("worker-a".to_string())
        );
        assert_eq!(
            updated_binding(&recorded, Some("worker-b".into()), false).unwrap(),
            Some("worker-b".to_string())
        );
    }

    #[test]
    fn delayed_close_response_cannot_restore_an_earlier_safe_revision() {
        let bindings = expected_bindings(&bound_profile(), "https://gateway.example").unwrap();
        let earlier = pair_view();
        let mut later = earlier.clone();
        later.received_at += 1.0;
        for worker in &mut later.workers {
            worker.control.revision = Some("rev-2".into());
            worker.state.as_mut().unwrap().control_revision = Some("rev-2".into());
        }
        let mut cache = GatewayCache::default();
        assert!(cache.publish_view(later.clone()));
        assert!(!cache.publish_view(earlier.clone()));
        let mut equally_dated = earlier.clone();
        equally_dated.received_at = later.received_at;
        assert!(!cache.publish_view(equally_dated));
        let mut attempt = CloseAttempt {
            id: 1,
            origin: "https://gateway.example".into(),
            bindings: bindings.clone(),
            revisions: response_revisions(&earlier, &bindings).unwrap(),
            response_received_at: Some(earlier.received_at),
        };
        assert!(
            manager_gateway::close_safety_for_bindings_at(&earlier, &bindings, NOW).safe_to_close
        );
        assert!(attempt_revision_mismatch(cache.view.as_ref().unwrap(), &attempt).is_some());
        assert!(attempt_revision_mismatch(&earlier, &attempt).is_none());
        attempt.response_received_at = Some(earlier.received_at + 1.0);
        assert!(attempt_revision_mismatch(&earlier, &attempt).is_some());
        attempt.response_received_at = None;
        assert!(attempt_revision_mismatch(&later, &attempt).is_some());
    }

    #[test]
    fn cache_view_is_discarded_when_the_saved_origin_changes() {
        let view = manager_view(vec![worker("image-1")], vec![]);
        let mut cache = GatewayCache {
            origin: Some("https://old.example".into()),
            view: Some(view.clone()),
            last_view: Some(Instant::now()),
            ..GatewayCache::default()
        };
        assert!(cache.view_for(Some("https://new.example")).is_none());
        assert!(cache.view.is_none(), "the old-origin view was invalidated");

        cache.origin = Some("https://old.example".into());
        cache.view = Some(view);
        assert!(cache.view_for(Some("https://old.example")).is_some());
        assert!(cache.view_for(None).is_none());
        assert!(cache.view.is_none(), "no view survives an unset origin");
    }

    #[test]
    fn launch_targets_the_profiles_own_user_data_directory_without_extra_flags() {
        let directory = Path::new(
            "/Users/x/Library/Application Support/relay/browser-profiles/0123456789abcdef01234567",
        );
        let arg = user_data_arg(directory);
        assert_eq!(
            arg,
            "--user-data-dir=/Users/x/Library/Application Support/relay/browser-profiles/0123456789abcdef01234567"
        );
        assert!(!arg.contains("disable"));
        assert!(!arg.contains("original"));
    }

    #[test]
    fn resolved_holds_clear_without_clearing_ownership_or_safety_errors() {
        let mut errors = HashMap::new();
        let mut attention = HashSet::new();
        errors.insert("p".to_string(), IDENTITY_HOLD.to_string());
        attention.insert("p".to_string());
        clear_resolved_errors(&mut errors, &mut attention, "p");
        assert!(
            errors.is_empty() && attention.is_empty(),
            "verified opens the hold"
        );

        errors.insert(
            "p".to_string(),
            "This profile's Chrome process is not verified open, so nothing was activated.".into(),
        );
        clear_resolved_errors(&mut errors, &mut attention, "p");
        assert!(errors.is_empty(), "a successful show clears its own error");

        errors.insert("p".to_string(), "Waiting for Gateway safety: video.".into());
        clear_resolved_errors(&mut errors, &mut attention, "p");
        assert!(
            errors.contains_key("p"),
            "a close-safety hold is not a transient show error"
        );
    }

    #[test]
    fn pairing_requires_the_saved_gateway_origin() {
        assert!(required_origin(None).is_err());
        assert_eq!(
            required_origin(Some("https://gateway.example".into())).unwrap(),
            "https://gateway.example"
        );
    }

    #[test]
    fn worker_ids_aggregate_each_explicit_binding_once() {
        let same = GatewayProfile {
            id: "profile-1".into(),
            unified_worker_id: None,
            audio_worker_id: None,
            image_worker_id: Some("same".into()),
            video_worker_id: Some("same".into()),
            binding_origin: None,
            unified_worker_generation: None,
            image_worker_generation: None,
            video_worker_generation: None,
        };
        assert_eq!(worker_ids(&same), vec!["same".to_string()]);
        let different = profile(Some("image-1"), Some("video-1"));
        assert_eq!(
            worker_ids(&different),
            vec!["image-1".to_string(), "video-1".to_string()]
        );
    }

    #[test]
    fn a_force_closed_account_tells_gateway_to_stop_dispatching() {
        // The ids come from the saved row, so dispatch is switched off before the killed
        // browser is forgotten — a force close must not leave Gateway assigning to a dead worker.
        let mut profile = sample_profile();
        profile.image_worker_id = Some("image-worker-1".into());
        profile.video_worker_id = Some("video-worker-1".into());
        profile.audio_worker_id = Some("".into());
        assert_eq!(
            bound_worker_ids(&profile),
            vec!["image-worker-1".to_string(), "video-worker-1".to_string()],
            "an unbound kind contributes nothing and a blank id is not sent"
        );
        profile.image_worker_id = None;
        profile.video_worker_id = None;
        assert!(bound_worker_ids(&profile).is_empty(), "an unbound account sends nothing");
    }

    #[test]
    fn a_new_open_clears_the_last_launch_s_seeding_line() {
        // The seeding map is session state keyed by profile id and survives a close, so an Open
        // that did not clear it would show the previous launch's result as this launch's.
        let mut inner = Inner::default();
        inner.seeding.insert("opened".into(), "not seeded — no worker token saved in Relay".into());
        inner.seeding.insert("other".into(), "connection verified in the browser".into());
        forget_last_launch(&mut inner, &["opened"]);
        assert!(
            !inner.seeding.contains_key("opened"),
            "the row shows no last-launch result until this launch seeds it"
        );
        assert!(
            inner.seeding.contains_key("other"),
            "another account's own line is left alone"
        );
    }

    fn bound_worker(id: &str, kind: &str, generation: &str, revision: &str) -> serde_json::Value {
        serde_json::json!({
            "worker_id": id,
            "kind": kind,
            "has_live_token": true,
            "control": {
                "dispatchEnabled": false,
                "closeRequested": true,
                "credentialGeneration": generation,
                "revision": revision
            },
            "state": {
                "activity": "idle",
                "paused": true,
                "observed_at": NOW - 5.0,
                "control_revision": revision
            },
            "receivedAt": NOW - 2.0,
            "fresh": true,
            "current_job": null,
            "held_jobs": [],
            "durableBusy": false,
            "safeToClose": true
        })
    }

    fn pair_view() -> manager_gateway::ManagerView {
        manager_view(
            vec![
                bound_worker("image-1", "image", "gen-image", "rev-1"),
                bound_worker("video-1", "video", "gen-video", "rev-1"),
            ],
            vec![account("flow", "account-1", &["image-1", "video-1"])],
        )
    }

    #[test]
    fn worker_generation_mapping_roundtrips_and_rejects_partial_or_invalid_data() {
        let mut stored = Stored::default();
        append_profile(&mut stored, "Bound").expect("profile");
        let profile = &mut stored.profiles[0];
        profile.image_worker_id = Some("image-1".into());
        profile.video_worker_id = Some("video-1".into());
        profile.binding_origin = Some("https://gateway.example:8787".into());
        profile.image_worker_generation = Some("gen-image".into());
        profile.video_worker_generation = Some("gen-video".into());
        assert!(validate_state(&stored).is_ok());

        let saved = serde_json::to_vec(&stored).expect("state encodes");
        let loaded = parse_state(&saved).expect("state reloads");
        assert_eq!(
            loaded.profiles[0].binding_origin.as_deref(),
            Some("https://gateway.example:8787")
        );
        assert_eq!(
            loaded.profiles[0].video_worker_generation.as_deref(),
            Some("gen-video")
        );
        // Older state without the new optional fields still loads as unknown/held.
        assert!(
            parse_state(br#"{"schema":1,"next_number":1,"profiles":[],"settings":{}}"#).is_ok()
        );

        let mut partial = stored.clone();
        partial.profiles[0].image_worker_generation = None;
        assert!(validate_state(&partial).is_err());

        let mut same_worker = stored.clone();
        same_worker.profiles[0].image_worker_id = Some("video-1".into());
        assert!(validate_state(&same_worker).is_err());

        let mut bad_origin = stored.clone();
        bad_origin.profiles[0].binding_origin = Some("https://gateway.example/path".into());
        assert!(validate_state(&bad_origin).is_err());
    }

    #[test]
    fn a_bound_kind_captures_its_generation_and_an_unbound_kind_stays_none() {
        let view = pair_view();
        assert_eq!(
            verified_generations(&view, None, Some("image-1"), Some("video-1"), NOW),
            Some((None, Some("gen-image".into()), Some("gen-video".into())))
        );
        assert!(
            verified_generations(&view, None, Some("image-1"), Some("image-1"), NOW).is_none(),
            "one worker cannot fill both kinds"
        );
        assert_eq!(
            verified_generations(&view, None, Some("image-1"), None, NOW),
            Some((None, Some("gen-image".into()), None)),
            "an image-only account verifies only its image worker"
        );

        let wrong_kind = manager_view(
            vec![
                bound_worker("image-1", "video", "gen-image", "rev-1"),
                bound_worker("video-1", "video", "gen-video", "rev-1"),
            ],
            vec![],
        );
        assert!(verified_generations(&wrong_kind, None, Some("image-1"), Some("video-1"), NOW).is_none());

        let without_generation = manager_view(
            vec![
                worker("image-1"),
                bound_worker("video-1", "video", "gen-video", "rev-1"),
            ],
            vec![],
        );
        assert!(
            verified_generations(&without_generation, None, Some("image-1"), Some("video-1"), NOW)
                .is_none(),
            "a missing generation is never invented"
        );

        let mut stale = pair_view();
        stale.received_at = NOW - 1000.0;
        assert!(verified_generations(&stale, None, Some("image-1"), Some("video-1"), NOW).is_none());
    }

    #[test]
    fn pacing_application_requires_every_bound_current_worker_and_saved_range() {
        let profiles = vec![bound_profile()];
        let requested = manager_gateway::Pacing {
            min_seconds: 1.5,
            max_seconds: 2.75,
        };
        let mut view = pair_view();
        for worker in &mut view.workers {
            worker.control.pacing = Some(requested.clone());
            worker.state.as_mut().unwrap().pacing = Some(requested.clone());
        }
        let applied = |view: &manager_gateway::ManagerView| {
            pacing_is_applied(view, &profiles, "https://gateway.example", &requested, NOW)
        };
        assert!(applied(&view));
        let mut missing = view.clone();
        missing.workers.pop();
        assert!(!applied(&missing));
        let mut different = view.clone();
        different.workers[1]
            .state
            .as_mut()
            .unwrap()
            .pacing
            .as_mut()
            .unwrap()
            .max_seconds = 15.0;
        assert!(!applied(&different), "one matching worker is insufficient");
        let mut old_revision = view.clone();
        old_revision.workers[1]
            .state
            .as_mut()
            .unwrap()
            .control_revision = Some("older".into());
        assert!(!applied(&old_revision));
        let mut old_source = view.clone();
        old_source.workers[1].state.as_mut().unwrap().observed_at =
            Some(NOW - view.max_age_seconds - 1.0);
        assert!(!applied(&old_source));
        let mut changed_generation = view.clone();
        changed_generation.workers[1].control.credential_generation = Some("replacement".into());
        assert!(!applied(&changed_generation));
        assert!(!pacing_is_applied(
            &view,
            &[],
            "https://gateway.example",
            &requested,
            NOW
        ));
        assert!(!pacing_is_applied(
            &view,
            &profiles,
            "https://other.example",
            &requested,
            NOW
        ));
        assert!(pacing_worker_ids(
            &view,
            &[profiles[0].clone(), profiles[0].clone()],
            "https://gateway.example",
            NOW
        )
        .is_err());
    }

    #[test]
    fn expected_bindings_require_two_kinds_generations_and_the_saved_origin() {
        let profile = bound_profile();
        let bindings = expected_bindings(&profile, "https://gateway.example").expect("bindings");
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].worker_id, "image-1");
        assert_eq!(bindings[0].kind, "image");
        assert_eq!(bindings[0].credential_generation, "gen-image");
        assert_eq!(bindings[1].worker_id, "video-1");
        assert_eq!(bindings[1].kind, "video");
        assert_eq!(bindings[1].credential_generation, "gen-video");

        let mut same_worker = profile.clone();
        same_worker.video_worker_id = same_worker.image_worker_id.clone();
        assert!(expected_bindings(&same_worker, "https://gateway.example").is_err());

        let mut only_image = profile.clone();
        only_image.video_worker_id = None;
        assert!(
            expected_bindings(&only_image, "https://gateway.example").is_err(),
            "one physical sibling keeps close pending"
        );

        let mut unknown_generation = profile.clone();
        unknown_generation.video_worker_generation = None;
        assert!(expected_bindings(&unknown_generation, "https://gateway.example").is_err());

        assert!(
            expected_bindings(&profile, "https://other.example").is_err(),
            "another origin invalidates the binding"
        );
    }

    #[test]
    fn pairing_fills_only_a_missing_initial_binding() {
        let mut stored = Stored::default();
        append_profile(&mut stored, "Pair").expect("profile");
        stored.profiles[0].unified_worker_id = None;
        stored.profiles[0].image_worker_id = Some("image-1".into());
        stored.profiles[0].video_worker_id = Some("video-1".into());

        fill_initial_bindings(&mut stored, "https://gateway.example", &pair_view(), NOW);
        assert_eq!(
            stored.profiles[0].image_worker_generation.as_deref(),
            Some("gen-image")
        );
        assert_eq!(
            stored.profiles[0].binding_origin.as_deref(),
            Some("https://gateway.example")
        );

        // A recorded binding is never silently replaced, including when the view disagrees.
        stored.profiles[0].image_worker_generation = Some("gen-old".into());
        stored.profiles[0].video_worker_generation = Some("gen-old-video".into());
        fill_initial_bindings(&mut stored, "https://gateway.example", &pair_view(), NOW);
        assert_eq!(
            stored.profiles[0].image_worker_generation.as_deref(),
            Some("gen-old")
        );
        assert_eq!(
            stored.profiles[0].video_worker_generation.as_deref(),
            Some("gen-old-video")
        );
    }

    #[test]
    fn control_response_must_cover_both_live_workers_with_this_attempt_revision() {
        let bindings =
            expected_bindings(&bound_profile(), "https://gateway.example").expect("bindings");
        let view = pair_view();
        let revisions = response_revisions(&view, &bindings).expect("both workers acknowledged");
        assert_eq!(revisions.get("image-1").map(String::as_str), Some("rev-1"));
        assert_eq!(revisions.get("video-1").map(String::as_str), Some("rev-1"));

        let partial = manager_view(
            vec![bound_worker("image-1", "image", "gen-image", "rev-1")],
            vec![],
        );
        assert!(
            response_revisions(&partial, &bindings).is_err(),
            "a partial response holds close"
        );

        let wrong_generation = manager_view(
            vec![
                bound_worker("image-1", "image", "gen-new", "rev-1"),
                bound_worker("video-1", "video", "gen-video", "rev-1"),
            ],
            vec![],
        );
        assert!(response_revisions(&wrong_generation, &bindings).is_err());

        let missing_revision = manager_view(
            vec![
                bound_worker("image-1", "image", "gen-image", ""),
                bound_worker("video-1", "video", "gen-video", ""),
            ],
            vec![],
        );
        assert!(response_revisions(&missing_revision, &bindings).is_err());
    }

    #[test]
    fn attempt_never_inherits_a_later_control_revision_or_another_binding() {
        let profile = bound_profile();
        let bindings = expected_bindings(&profile, "https://gateway.example").expect("bindings");
        let attempt = CloseAttempt {
            id: 1,
            origin: "https://gateway.example".into(),
            bindings: bindings.clone(),
            revisions: HashMap::from([
                ("image-1".to_string(), "rev-7".to_string()),
                ("video-1".to_string(), "rev-7".to_string()),
            ]),
            response_received_at: Some(NOW),
        };
        let issued = manager_view(
            vec![
                bound_worker("image-1", "image", "gen-image", "rev-7"),
                bound_worker("video-1", "video", "gen-video", "rev-7"),
            ],
            vec![],
        );
        assert!(attempt_revision_mismatch(&issued, &attempt).is_none());
        assert!(attempt_is_current(
            &attempt,
            "https://gateway.example",
            &bindings
        ));
        assert!(
            !attempt_is_current(&attempt, "https://other.example", &bindings),
            "origin change invalidates the attempt"
        );
        let mut rebound = bindings.clone();
        rebound[1].credential_generation = "gen-new".into();
        assert!(
            !attempt_is_current(&attempt, "https://gateway.example", &rebound),
            "binding change invalidates the attempt"
        );

        let later = manager_view(
            vec![
                bound_worker("image-1", "image", "gen-image", "rev-8"),
                bound_worker("video-1", "video", "gen-video", "rev-8"),
            ],
            vec![],
        );
        // The typed safety helper alone would accept the later self-consistent revision; the
        // attempt anchor rejects it because it is not the revision THIS close requested.
        assert!(
            manager_gateway::close_safety_for_bindings_at(&later, &bindings, NOW).safe_to_close
        );
        assert!(attempt_revision_mismatch(&later, &attempt).is_some());
    }

    #[test]
    fn unified_worker_binding_validates_captures_generation_and_drives_pacing_without_legacy_pair() {
        let mut stored = Stored::default();
        append_profile(&mut stored, "Unified").expect("profile");
        stored.profiles[0].unified_worker_id = Some("story-studio-1".into());
        stored.profiles[0].binding_origin = Some("https://gateway.example:8787".into());
        stored.profiles[0].unified_worker_generation = Some("gen-unified".into());
        assert!(validate_state(&stored).is_ok());

        let saved = serde_json::to_vec(&stored).expect("state encodes");
        let reloaded = parse_state(&saved).expect("state reloads");
        assert_eq!(
            reloaded.profiles[0].unified_worker_id.as_deref(),
            Some("story-studio-1")
        );
        assert_eq!(
            reloaded.profiles[0].unified_worker_generation.as_deref(),
            Some("gen-unified")
        );

        // Missing generation for unified worker (with no legacy pair) is incomplete.
        let mut incomplete = stored.clone();
        incomplete.profiles[0].unified_worker_generation = None;
        assert!(validate_state(&incomplete).is_err());

        let requested = manager_gateway::Pacing {
            min_seconds: 5.0,
            max_seconds: 15.0,
        };
        let mut unified_worker = bound_worker("story-studio-1", "all", "gen-unified", "rev-1");
        unified_worker["control"]["pacing"] = serde_json::to_value(&requested).unwrap();
        unified_worker["state"]["pacing"] = serde_json::to_value(&requested).unwrap();
        let view = manager_view(
            vec![unified_worker],
            vec![account("flow", "account-1", &["story-studio-1"])],
        );

        assert_eq!(
            verified_generations(&view, Some("story-studio-1"), None, None, NOW),
            Some((Some("gen-unified".into()), None, None))
        );

        let gp = GatewayProfile::from_stored(&stored.profiles[0]);
        let bindings =
            expected_bindings(&gp, "https://gateway.example:8787").expect("unified bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].worker_id, "story-studio-1");
        assert_eq!(bindings[0].kind, "all");
        assert_eq!(bindings[0].credential_generation, "gen-unified");

        assert_eq!(
            pacing_worker_ids(&view, std::slice::from_ref(&gp), "https://gateway.example:8787", NOW)
                .unwrap(),
            vec!["story-studio-1".to_string()]
        );
        assert!(pacing_is_applied(
            &view,
            &[gp],
            "https://gateway.example:8787",
            &requested,
            NOW
        ));

        // fill_initial_bindings fills unified_worker_generation automatically.
        let mut fresh = Stored::default();
        append_profile(&mut fresh, "Pair Unified").expect("profile");
        fresh.profiles[0].unified_worker_id = Some("story-studio-1".into());
        fill_initial_bindings(&mut fresh, "https://gateway.example:8787", &view, NOW);
        assert_eq!(
            fresh.profiles[0].unified_worker_generation.as_deref(),
            Some("gen-unified")
        );
        assert_eq!(
            fresh.profiles[0].binding_origin.as_deref(),
            Some("https://gateway.example:8787")
        );
    }

    #[test]
    fn bound_worker_ids_in_stored_supports_multiple_unified_profiles_legacy_fallback_and_audio() {
        let mut stored = Stored::default();
        append_profile(&mut stored, "One").expect("one");
        append_profile(&mut stored, "Two").expect("two");
        assert_eq!(
            bound_worker_ids_in_stored(&stored, "unified"),
            vec!["one".to_string(), "two".to_string()]
        );
        stored.profiles[0].unified_worker_id = None;
        stored.profiles[1].unified_worker_id = None;
        assert!(bound_worker_ids_in_stored(&stored, "unified").is_empty());

        stored.profiles[0].unified_worker_id = Some("story-studio-1".into());
        stored.profiles[1].unified_worker_id = Some("story-studio-2".into());
        stored.profiles[1].audio_worker_id = Some("audio-2".into());
        assert_eq!(
            bound_worker_ids_in_stored(&stored, "unified"),
            vec!["story-studio-1".to_string(), "story-studio-2".to_string()]
        );
        assert_eq!(
            bound_worker_ids_in_stored(&stored, "audio"),
            vec!["audio-2".to_string()]
        );

        // Legacy profile without unified_worker_id falls back to story-studio-1 when another kind is bound.
        let mut legacy = Stored::default();
        append_profile(&mut legacy, "Legacy").expect("legacy");
        legacy.profiles[0].unified_worker_id = None;
        legacy.profiles[0].image_worker_id = Some("image-1".into());
        assert_eq!(
            bound_worker_ids_in_stored(&legacy, "unified"),
            vec!["story-studio-1".to_string()]
        );
    }

    #[test]
    fn signin_command_has_zero_debugging_flags() {
        let cmd = signin_command(
            Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            Path::new("/tmp/relay-profile-1"),
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["--user-data-dir=/tmp/relay-profile-1"]);
        assert!(!args.iter().any(|arg| arg.contains("remote-debugging")));
        assert!(!args
            .iter()
            .any(|arg| arg.contains("enable-unsafe-extension-debugging")));
        assert!(!args.iter().any(|arg| arg.contains("enable-automation")));
    }

    #[test]
    fn stored_profile_deserializes_legacy_records_with_signin_opened_false() {
        let legacy = serde_json::json!({
            "id": "0123456789abcdef01234567",
            "number": 1,
            "label": "Account 1",
            "enabled": true,
            "desired_open": false,
            "image_worker_id": null,
            "video_worker_id": null
        });
        let parsed: StoredProfile = serde_json::from_value(legacy).expect("legacy profile parses");
        assert!(!parsed.signin_opened);
    }

    #[test]
    fn owned_profile_prefers_graceful_close_over_lease_kill_and_stays_error_free_within_grace() {
        assert_eq!(close_action(true, true), CloseAction::Owned);
        assert_eq!(close_action(false, true), CloseAction::Leased);
        assert_eq!(close_action(false, false), CloseAction::None);
        assert_eq!(term_retry_error(0.0), None);
        assert_eq!(term_retry_error(CLOSE_GRACE_SECONDS - 0.1), None);
        assert!(term_retry_error(CLOSE_GRACE_SECONDS).is_some());
    }

    #[test]
    fn default_worker_id_slugifies_emails_deduplicates_and_falls_back() {
        let mut stored = Stored::default();
        append_profile(&mut stored, "terencefan12@gmail.com").expect("first");
        assert_eq!(
            stored.profiles[0].unified_worker_id.as_deref(),
            Some("terencefan12")
        );
        append_profile(&mut stored, "terencefan12@outlook.com").expect("duplicate");
        assert_eq!(
            stored.profiles[1].unified_worker_id.as_deref(),
            Some("terencefan12-2")
        );
        append_profile(&mut stored, "!!!").expect("fallback");
        assert_eq!(
            stored.profiles[2].unified_worker_id.as_deref(),
            Some("account-3")
        );
    }
}
