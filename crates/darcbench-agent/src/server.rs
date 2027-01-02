//! The local dashboard server.
//!
//! # Security posture
//!
//! * Binds `127.0.0.1` unless explicitly told otherwise.
//! * The UI shell, its assets, `/healthz` and `/api/v1/meta` are public.
//!   Inventory, runs, event streams and reports require authentication.
//! * **Mutating endpoints require the `Authorization` header specifically**,
//!   never the cookie alone. A browser attaches cookies to cross-site requests
//!   but cannot attach a custom header without a successful CORS preflight,
//!   which is refused. That is the CSRF defence.
//! * `EventSource` cannot send headers, so the SSE stream accepts the cookie.
//!   Streaming is read-only, so cookie-only auth there is not a CSRF risk.
//! * No CORS headers are ever emitted, so no other origin can read a response.
//! * The API surface is closed: profiles and module ids are validated against
//!   an allow-list. Nothing accepts a path, a command or a URL.

use std::sync::Arc;

use axum::extract::{rejection::JsonRejection, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use darcbench_inventory::{Inventory, RedactionPolicy};
use darcbench_protocol::events::Envelope;
use darcbench_protocol::{ModuleId, Profile, RunId};
use serde::{Deserialize, Serialize};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

use crate::config::AccessToken;
use crate::runner::{
    PlanProfile, RunError, RunManager, RunPlan, StoredReplayError, AGENT_VERSION,
    STANDARD_LOCAL_MODULES,
};
use crate::ui;

mod history;
mod replay;
mod review;

/// Prefix of the session cookie the UI exchanges its bootstrap token for.
const SESSION_COOKIE: &str = "darcbench_session";

/// Browsers share cookies between ports of one host. Two agents reached over
/// two SSH tunnels to 127.0.0.1 would otherwise replace each other's session.
/// The suffix identifies this server process and reveals nothing: the secret
/// it is derived from has 256 bits of entropy.
fn session_cookie_name(session: &AccessToken) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(session.expose().as_bytes());
    format!("{SESSION_COOKIE}_{}", hex::encode(&digest[..6]))
}

/// Reading, parsing and hashing a long run's evidence takes long enough to
/// hold up the watchdog, live events and cancellation on a one-CPU host.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work).await.map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "The request could not be completed.",
        )
    })?
}

// A review, a replay and a download can all decode the same large bundle.
// Keep the shared slot until the blocking task finishes, even if the
// request has already been cancelled. Transfers and live controls run
// outside this slot.
static RECORDING_READ: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

async fn recording_read<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let slot = RECORDING_READ.acquire().await.map_err(|_| {
        ApiError::new(
            StatusCode::CONFLICT,
            "state_busy",
            "The recording reader is unavailable.",
        )
    })?;
    blocking(move || {
        let _slot = slot;
        work()
    })
    .await
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) manager: Arc<RunManager>,
    pub(crate) token: AccessToken,
    pub(crate) session: AccessToken,
    pub(crate) loopback_only: bool,
}

impl AppState {
    /// Take the read lock inside the blocking task. A disconnected client
    /// can drop its handler while verification is still using the CPU.
    fn history_lock(&self) -> Result<std::fs::File, ApiError> {
        self.manager.history_lock().map_err(|_| {
            ApiError::new(
                StatusCode::CONFLICT,
                "state_busy",
                "Cannot open saved results right now. Wait for the active operation to finish and try again.",
            )
        })
    }
}

pub(crate) fn router(state: AppState) -> Router {
    Router::new()
        // --- unauthenticated -------------------------------------------
        .route("/healthz", get(healthz))
        .route("/api/v1/meta", get(meta))
        // --- authenticated ----------------------------------------------
        .route("/api/v1/session", post(create_session))
        .route("/api/v1/inventory", get(inventory))
        .route("/api/v1/profiles", get(profiles))
        .route("/api/v1/modules", get(modules))
        .route("/api/v1/preflight", post(preview_run))
        .route("/api/v1/runs", get(history::list).post(create_run))
        .route("/api/v1/runs/{run_id}", get(get_run))
        .route("/api/v1/runs/{run_id}/cancel", post(cancel_run))
        .route("/api/v1/runs/{run_id}/events", get(stream_events))
        .route("/api/v1/runs/{run_id}/recording", get(stream_recording))
        .route("/api/v1/runs/{run_id}/review", get(review::get_review))
        .route("/api/v1/runs/{run_id}/score", get(review::get_score))
        .route("/api/v1/runs/{run_id}/sheet", get(review::get_sheet))
        .route("/api/v1/runs/{run_id}/samples", get(review::get_samples))
        .route("/api/v1/runs/{run_id}/peaks", get(review::get_peaks))
        .route("/api/v1/runs/{run_id}/bundle", get(get_bundle))
        .route("/api/v1/runs/{run_id}/report", get(get_report))
        .route(
            "/api/v1/runs/{baseline}/compare/{candidate}",
            get(compare_runs),
        )
        // --- static UI -----------------------------------------------------
        .fallback(get(serve_ui))
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

/// What a request proved about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Auth {
    /// Presented the token in the `Authorization` header. Permitted to mutate.
    Header,
    /// Presented a session cookie or legacy query credential. Read-only.
    Ambient,
}

fn authenticate(
    headers: &HeaderMap,
    query_token: Option<&str>,
    token: &AccessToken,
    session: &AccessToken,
) -> Option<Auth> {
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = value.strip_prefix("Bearer ") {
            if token.matches(bearer.trim()) {
                return Some(Auth::Header);
            }
        }
    }
    if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie.split(';') {
            if let Some((name, value)) = part.trim().split_once('=') {
                if name == session_cookie_name(session) && session.matches(value) {
                    return Some(Auth::Ambient);
                }
            }
        }
    }
    if let Some(candidate) = query_token {
        if token.matches(candidate) {
            return Some(Auth::Ambient);
        }
    }
    None
}

fn require(
    headers: &HeaderMap,
    query: &TokenQuery,
    state: &AppState,
    mutating: bool,
) -> Result<Auth, ApiError> {
    match authenticate(
        headers,
        query.token.as_deref(),
        &state.token,
        &state.session,
    ) {
        Some(Auth::Header) => Ok(Auth::Header),
        Some(Auth::Ambient) if !mutating => Ok(Auth::Ambient),
        Some(Auth::Ambient) => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "csrf_protection",
            "Mutating requests must present the token in the Authorization header, not a cookie \
             or query string.",
        )),
        None => Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "A valid DARCBench access token is required.",
        )),
    }
}

/// Whether the browser reached us over TLS, as reported by a terminating proxy.
///
/// Only ever used to decide whether to mark our own cookie `Secure`, never as an
/// authorisation input - so a client that lies about it gains nothing. The
/// header may carry a comma-separated chain; the first entry is the client-facing
/// hop.
fn request_is_over_tls(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(',').next().unwrap_or("").trim())
        .is_some_and(|proto| proto.eq_ignore_ascii_case("https"))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TokenQuery {
    pub(crate) token: Option<String>,
    /// SSE replay position, mirroring the `Last-Event-ID` header.
    pub(crate) last_event_id: Option<u64>,
}

// ---------------------------------------------------------------------------
// Error model
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub(crate) struct ApiError {
    #[serde(skip)]
    status: StatusCode,
    /// Stable machine-readable code. Clients branch on this, never on `message`.
    pub(crate) code: String,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

impl ApiError {
    fn new(status: StatusCode, code: &str, message: &str) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            detail: None,
        }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self)).into_response()
    }
}

impl From<RunError> for ApiError {
    fn from(error: RunError) -> Self {
        match error {
            RunError::ShuttingDown => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "agent_stopping",
                "The agent is stopping and cannot accept another run.",
            ),
            RunError::Busy(detail) => ApiError::new(
                StatusCode::CONFLICT,
                "state_busy",
                "The agent state is busy. Wait for the active run, history check or cleanup to finish.",
            )
            .with_detail(detail),
            RunError::AlreadyRunning(id) => ApiError::new(
                StatusCode::CONFLICT,
                "run_in_progress",
                "Another benchmark run is already in progress. Two concurrent runs would \
                 measure each other.",
            )
            .with_detail(id.to_string()),
            RunError::UnknownModules(ref list) => ApiError::new(
                StatusCode::BAD_REQUEST,
                "unknown_module",
                "One or more requested modules are not in this agent's allow-list.",
            )
            .with_detail(list.clone()),
            RunError::InvalidPlan { code, message } => {
                ApiError::new(StatusCode::BAD_REQUEST, code, &message)
            }
            RunError::NoModules(profile) => ApiError::new(
                StatusCode::BAD_REQUEST,
                "profile_unavailable",
                "This profile has no implemented modules in this build.",
            )
            .with_detail(profile.to_string()),
            other => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "The agent could not complete the request.",
            )
            .with_detail(other.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "agent_version": AGENT_VERSION }))
}

/// Unauthenticated capability advertisement.
///
/// Deliberately contains nothing about the machine: an unauthenticated caller
/// learns that a DARCBench agent is here and which protocol it speaks, and
/// nothing else.
async fn meta(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "product": "DARCBench",
        "agent_version": AGENT_VERSION,
        "protocol": darcbench_protocol::PROTOCOL_VERSION,
        "bundle_schema": darcbench_protocol::BUNDLE_SCHEMA_VERSION,
        "scoring_model": state.manager.model().version,
        "scoring_calibrated": state.manager.model().reference.calibrated,
        "authentication_required": true,
        "loopback_only": state.loopback_only,
    }))
}

/// Exchanges a bootstrap token for a session cookie.
///
/// The UI removes the bootstrap fragment and submits the bearer in a header.
/// The resulting read-only cookie has a distinct credential.
async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    // Read-only auth is sufficient here: this endpoint grants nothing the
    // caller did not already prove it holds.
    require(&headers, &query, &state, false)?;

    let prefix = match headers.get("x-forwarded-prefix") {
        None => "/".to_string(),
        Some(raw) => raw
            .to_str()
            .ok()
            .and_then(|prefix| crate::proxy::validate_location(prefix).ok())
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_prefix",
                    "Invalid dashboard prefix.",
                )
            })?,
    };
    let mut cookie = format!(
        "{}={}; Path={prefix}; HttpOnly; SameSite=Strict; Max-Age=86400",
        session_cookie_name(&state.session),
        state.session.expose()
    );
    // `Secure` must reflect how the *browser* reached us, not how the agent
    // bound its socket. The agent always speaks plain HTTP; TLS is terminated
    // by a tunnel or a reverse proxy, which announces it with
    // `X-Forwarded-Proto`. Setting `Secure` on a plain-HTTP connection makes the
    // browser silently discard the cookie, and the SSE stream - which can only
    // authenticate by cookie - then fails with 401. Getting this backwards
    // breaks the dashboard for every non-loopback HTTP deployment.
    if request_is_over_tls(&headers) {
        cookie.push_str("; Secure");
    }

    let mut response = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    Ok(response)
}

#[derive(Debug, Deserialize)]
pub(crate) struct InventoryQuery {
    #[serde(flatten)]
    pub(crate) auth: TokenQuery,
    /// Opt-in to unredacted output. Requires a loopback bind and a bearer.
    #[serde(default)]
    pub(crate) include_sensitive: bool,
}

async fn inventory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<InventoryQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let auth = require(&headers, &query.auth, &state, false)?;

    let reveal = query.include_sensitive && state.loopback_only && auth == Auth::Header;
    blocking(move || inventory_value(reveal)).await.map(Json)
}

fn inventory_value(reveal: bool) -> Result<serde_json::Value, ApiError> {
    let inventory = Inventory::collect();
    // A loopback listener can be behind a proxy or tunnel. A read-only
    // session or a URL alone never authorises disclosure.
    let policy = if reveal {
        RedactionPolicy::Reveal
    } else {
        RedactionPolicy::Redact
    };
    let value =
        darcbench_inventory::redact::with_policy(policy, || serde_json::to_value(&inventory))
            .map_err(|e| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "inventory encoding failed",
                )
                .with_detail(e.to_string())
            })?;

    Ok(serde_json::json!({
        "inventory": value,
        "memory_capacity": inventory.memory_capacity(),
        "redacted": policy == RedactionPolicy::Redact,
        "performance_digest": inventory.performance_digest(),
    }))
}

async fn profiles(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require(&headers, &query, &state, false)?;
    let registry = state.manager.registry();
    let mut entries: Vec<serde_json::Value> = [
        Profile::Quick,
        Profile::Standard,
        Profile::Deep,
        Profile::Endurance,
        Profile::ReadOnly,
        Profile::WebOnly,
    ]
    .into_iter()
    .map(|profile| {
        let modules = registry.modules_for_profile(profile);
        let (min, max) = profile.nominal_duration_minutes();
        serde_json::json!({
            "key": profile.as_str(),
            "standard": profile.is_standard(),
            "nominal_minutes": [min, max],
            "modules": modules.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "available": !modules.is_empty(),
        })
    })
    .collect();
    let local = RunPlan::from_selection(registry, PlanProfile::StandardLocal, None, None);
    entries.insert(
        2,
        serde_json::json!({
            "key": "standard_local",
            "standard": false,
            "nominal_minutes": Profile::Standard.nominal_duration_minutes(),
            "modules": STANDARD_LOCAL_MODULES,
            "available": local.is_ok(),
        }),
    );
    Ok(Json(serde_json::json!({ "profiles": entries })))
}

async fn modules(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require(&headers, &query, &state, false)?;
    Ok(Json(
        serde_json::json!({ "modules": state.manager.registry().manifests() }),
    ))
}

// A typo in a module selection or duration would silently expand the
// operator's request. The preview and launch routes share the same parser.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRunRequest {
    #[serde(default)]
    pub(crate) profile: Option<String>,
    /// Explicit module selection. Any value here forces the run to be `Custom`.
    #[serde(default)]
    pub(crate) modules: Option<Vec<String>>,
    /// Proceed despite non-blocking preflight warnings. Never clears a blocker.
    #[serde(default)]
    pub(crate) force: bool,
    /// How long a cycling profile keeps repeating its module set.
    ///
    /// Only `endurance` cycles, and any value here forces the run to `Custom`
    /// for the same reason an explicit module list does: an endurance run of a
    /// different length measures a different amount of decline, so it is not
    /// comparable with one that ran the standard hour.
    #[serde(default)]
    pub(crate) duration_minutes: Option<u32>,
}

impl From<JsonRejection> for ApiError {
    fn from(error: JsonRejection) -> Self {
        ApiError::new(
            error.status(),
            "invalid_run_request",
            "Expected a JSON object with only profile, modules, force and duration_minutes.",
        )
    }
}

fn resolve_plan(manager: &RunManager, request: CreateRunRequest) -> Result<RunPlan, ApiError> {
    let profile = match request.profile.as_deref() {
        Some(raw) => raw.parse::<PlanProfile>().map_err(|e| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "unknown_profile",
                "Unknown profile.",
            )
            .with_detail(e.to_string())
        })?,
        None => PlanProfile::Builtin(Profile::Quick),
    };

    let modules = match request.modules {
        Some(raw) => {
            let mut parsed = Vec::with_capacity(raw.len());
            for name in raw {
                parsed.push(name.parse::<ModuleId>().map_err(|e| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_module_id",
                        "A module id was not well formed.",
                    )
                    .with_detail(e.to_string())
                })?);
            }
            Some(parsed)
        }
        None => None,
    };
    Ok(RunPlan::from_selection(
        manager.registry(),
        profile,
        modules,
        request.duration_minutes,
    )?)
}

async fn preview_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
    request: Result<Json<CreateRunRequest>, JsonRejection>,
) -> Result<Json<darcbench_protocol::events::PreflightCompleted>, ApiError> {
    require(&headers, &query, &state, true)?;
    let Json(request) = request?;
    let plan = resolve_plan(&state.manager, request)?;
    let result = tokio::task::spawn_blocking(move || state.manager.preview(&plan))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "preflight_failed",
                "Could not inspect this machine.",
            )
        })?;
    Ok(Json(result))
}

async fn create_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
    request: Result<Json<CreateRunRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    require(&headers, &query, &state, true)?;
    let Json(request) = request?;
    let force = request.force;
    let plan = resolve_plan(&state.manager, request)?;
    let handle = state.manager.start(plan, force)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "run_id": handle.id,
            "profile": handle.profile,
            "modules": handle.modules,
            "events_url": format!("/api/v1/runs/{}/events", handle.id),
        })),
    ))
}

/// Keep the live RunSummary contract after the originating process exits.
/// The index stores versions alongside IDs for comparison. The API advertises
/// IDs in both cases and preserves the measured start time and last pass.
fn indexed_summary(indexed: &crate::index::IndexedRun) -> serde_json::Value {
    let modules: Vec<_> = indexed
        .modules
        .iter()
        .map(|entry| entry.split_once('@').map_or(entry.as_str(), |(id, _)| id))
        .collect();
    serde_json::json!({
        "run_id": indexed.run_id,
        "profile": indexed.profile,
        "state": indexed.run_state.to_lowercase(),
        "created_at": indexed.started_at,
        "finished_at": indexed.finished_at,
        "modules": modules,
        "progress": indexed.progress,
        "total_score": indexed.total_score,
        "result_state": indexed.result_state,
        "stopped_because": indexed.stopped_because,
    })
}

async fn list_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require(&headers, &query, &state, false)?;
    blocking(move || merged_runs(&state)).await
}

fn merged_runs(state: &AppState) -> Result<Json<serde_json::Value>, ApiError> {
    // Live runs first, then the index. The two answer different questions and
    // both belong in one list: the manager knows about the run happening right
    // now, which has no bundle yet and therefore no index row, and the index
    // knows about every run this state directory has ever completed - including
    // those executed by a previous process, which the manager has never heard
    // of. Listing only the manager was the old behaviour, and it meant a fresh
    // `serve` reported zero runs next to five hundred bundles on disk.
    let live = state.manager.list();
    let known: std::collections::HashSet<String> =
        live.iter().map(|run| run.run_id.to_string()).collect();
    let mut runs: Vec<serde_json::Value> = live
        .iter()
        .map(|run| serde_json::to_value(run).unwrap_or(serde_json::Value::Null))
        .collect();
    for indexed in state
        .manager
        .index()
        .list(crate::index::HISTORY_PAGE_LIMIT)
        .unwrap_or_default()
    {
        // The in-memory fallback index may outlive a prune by a different
        // process. A stale row cannot make a missing or replaced artifact visible.
        if known.contains(&indexed.run_id)
            || !indexed.run_id.parse::<RunId>().is_ok_and(|id| {
                state
                    .manager
                    .bundle_metadata(&id)
                    .is_some_and(|meta| indexed.matches_file(&meta))
            })
        {
            continue;
        }
        runs.push(indexed_summary(&indexed));
    }
    Ok(Json(serde_json::json!({ "runs": runs })))
}

/// `GET /api/v1/runs/{baseline}/compare/{candidate}`.
///
/// Validate the selected bundles off the async executor before comparing.
async fn compare_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((baseline, candidate)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require(&headers, &query, &state, false)?;
    let baseline = parse_run_id(&baseline)?;
    let candidate = parse_run_id(&candidate)?;

    recording_read(move || {
        let _read = state.history_lock()?;
        let comparison = state
            .manager
            .compare_saved(&baseline, &candidate)
            .map_err(|_| {
                ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "unreadable_comparison",
                    "The selected results could not be read or verified.",
                )
            })?;
        let Some(comparison) = comparison else {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_run",
                "One or both runs are not in this agent's state directory.",
            ));
        };

        Ok(Json(serde_json::json!({
            "baseline": comparison.baseline.comparison_summary(),
            "candidate": comparison.candidate.comparison_summary(),
            "comparable": comparison.comparable,
            "comparability_status": comparison.comparability_status.as_str(),
            "incomparable_reasons": comparison.incomparable_reasons,
            "comparability_unknown_reasons": comparison.comparability_unknown_reasons,
            "web_latency": comparison.web_latency,
            "metrics": comparison.metric_summaries(),
            "unmatched": comparison.unmatched,
        })))
    })
    .await
}

fn parse_run_id(raw: &str) -> Result<RunId, ApiError> {
    raw.parse::<RunId>().map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_run_id",
            "Malformed run id.",
        )
        .with_detail(e.to_string())
    })
}

async fn get_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<TokenQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require(&headers, &query, &state, false)?;
    let id = parse_run_id(&run_id)?;
    if let Some(handle) = state.manager.get(&id) {
        return Ok(Json(serde_json::json!({
            "summary": handle.summary(),
            "last_seq": handle.last_seq(),
        })));
    }
    // Not a run of this process. The index knows every run this state directory
    // has completed, so answer from the row in the same shape `list_runs` uses
    // - otherwise the list shows a run whose detail view 404s.
    //
    // `last_seq` is null rather than counted: for a finished run it exists only
    // to resume an SSE stream, the clients derive their position from the events
    // themselves, and reading the whole log to produce a number nobody consumes
    // is not worth a file read per request.
    // The archive index and file metadata can block on disk. This small
    // lookup does not need the recording slot or a full history scan.
    blocking(move || {
        let indexed = state
            .manager
            .index()
            .get(id.as_str())
            .ok()
            .flatten()
            .filter(|row| {
                state
                    .manager
                    .bundle_metadata(&id)
                    .is_some_and(|meta| row.matches_file(&meta))
            })
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown_run", "No such run."))?;
        Ok(Json(serde_json::json!({
            "summary": indexed_summary(&indexed),
            "last_seq": serde_json::Value::Null,
        })))
    })
    .await
}

async fn cancel_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<TokenQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require(&headers, &query, &state, true)?;
    let id = parse_run_id(&run_id)?;
    let handle = state.manager.get(&id);
    // The answer must not depend on whether this process still remembers the
    // run. A result on disk is just as finished.
    if handle.as_ref().is_some_and(|run| run.state().is_terminal())
        || (handle.is_none() && state.manager.bundle_metadata(&id).is_some())
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "run_finished",
            "The run has already finished.",
        ));
    }
    let handle = handle
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown_run", "No such run."))?;
    handle.cancel();
    Ok(Json(
        serde_json::json!({ "run_id": handle.id, "cancelling": true }),
    ))
}

async fn get_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    require(&headers, &query, &state, false)?;
    let id = parse_run_id(&run_id)?;
    let bytes = recording_read(move || bundle_bytes(&state, &id)).await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

/// The live handle owns its immutable bundle. Historical results remain
/// local to this blocking request, with their usual signature checks.
fn with_bundle<T>(
    state: &AppState,
    id: &RunId,
    incomplete: &'static str,
    live: impl FnOnce(&darcbench_report::Bundle) -> T,
    stored: impl FnOnce(&darcbench_report::AuthenticatedBundle) -> T,
) -> Result<T, ApiError> {
    if let Some(handle) = state.manager.get(id) {
        let bundle = handle
            .bundle()
            .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "run_incomplete", incomplete))?;
        let _read = state.history_lock()?;
        return Ok(live(bundle));
    }
    let _read = state.history_lock()?;
    let bundle = state
        .manager
        .stored_bundle(id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown_run", "No such run."))?;
    Ok(stored(&bundle))
}

fn private_diagnostic() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "legacy_private_diagnostic",
        "This recording may include private container output. Open the summary or verify the original locally.",
    )
}

fn bundle_bytes(state: &AppState, id: &RunId) -> Result<Vec<u8>, ApiError> {
    with_bundle(
        state,
        id,
        "The run has not finished, so there is no result bundle yet.",
        public_bytes,
        |bundle| public_bytes(bundle),
    )?
}

fn public_bytes(bundle: &darcbench_report::Bundle) -> Result<Vec<u8>, ApiError> {
    let bytes = bundle.redacted_json().map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "bundle encoding failed",
        )
        .with_detail(e.to_string())
    })?;
    bytes.ok_or_else(|| {
        if bundle.has_private_diagnostic() {
            return private_diagnostic();
        }
        ApiError::new(
            StatusCode::CONFLICT,
            "legacy_private_inventory",
            "This historical signature covers private mount data or a hardware address. Verify the original bundle locally.",
        )
    })
}

async fn get_report(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    require(&headers, &query, &state, false)?;
    let id = parse_run_id(&run_id)?;
    let html = recording_read(move || report_html(&state, &id)).await?;
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response())
}

fn report_html(state: &AppState, id: &RunId) -> Result<String, ApiError> {
    with_bundle(
        state,
        id,
        "The run has not finished.",
        darcbench_report::html::render,
        darcbench_report::html::render_authenticated,
    )
}

/// Boxed so the live and the replayed-from-disk paths can share one return
/// type. Both are `Stream`s of the same items; only their origin differs.
type EventStream =
    std::pin::Pin<Box<dyn Stream<Item = Result<SseEvent, std::convert::Infallible>> + Send>>;

/// One protocol envelope as one SSE frame, `seq` carried as the event id so a
/// reconnecting client can resume with `Last-Event-ID`.
fn sse_from(envelope: &Envelope) -> SseEvent {
    let payload = serde_json::to_string(envelope).unwrap_or_else(|_| "{}".to_string());
    sse_payload(envelope.seq, envelope.kind(), &payload)
}

fn sse_payload(seq: u64, kind: &str, payload: &str) -> SseEvent {
    SseEvent::default()
        .id(seq.to_string())
        .event(kind)
        .data(payload)
}

/// End a lagged subscription before delivering anything after the gap.
/// EventSource can then reconnect with the last ID it actually received.
fn contiguous<T: Clone + Send + 'static>(
    receiver: tokio::sync::broadcast::Receiver<T>,
) -> impl Stream<Item = T> {
    BroadcastStream::new(receiver)
        .take_while(Result::is_ok)
        .filter_map(Result::ok)
}

fn replay_cursor(headers: &HeaderMap, query: &TokenQuery) -> Option<u64> {
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .or(query.last_event_id)
}

/// A saved review must validate disk evidence even if the entire run is
/// still buffered. Never fall back to live events or subscribe to updates.
async fn stream_recording(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    require(&headers, &query, &state, false)?;
    let id = parse_run_id(&run_id)?;
    recorded_events(state, id, replay_cursor(&headers, &query)).await
}

async fn recorded_events(
    state: AppState,
    id: RunId,
    last_seen: Option<u64>,
) -> Result<Response, ApiError> {
    let manager = state.manager.clone();
    let replay = recording_read(move || {
        let _read = state.history_lock()?;
        state
            .manager
            .stored_replay(&id, last_seen)
            .map_err(|error| match error {
                StoredReplayError::PrivateDiagnostic => private_diagnostic(),
                StoredReplayError::LogUnavailable => ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "event_log_unreadable",
                    "The run exists and its bundle is readable, but `events.ndjson` is \
                         missing or contains a record that could not be decoded.",
                ),
                StoredReplayError::UnknownRun => {
                    ApiError::new(StatusCode::NOT_FOUND, "unknown_run", "No such run.")
                }
            })
    })
    .await?;
    let stream = replay::StoredEvents::new(replay, manager);
    // No keep-alive: this stream ends on its own once the log is drained.
    Ok(Sse::new(Box::pin(stream) as EventStream).into_response())
}

/// Server-Sent Events stream for a run.
///
/// Replay: a reconnecting client sends `Last-Event-ID` (or `?last_event_id=`)
/// and receives every event after that sequence number, then joins the live
/// stream. If the requested position has fallen out of the replay buffer the
/// client is told to refetch rather than handed an undetectable gap.
async fn stream_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    require(&headers, &query, &state, false)?;
    let id = parse_run_id(&run_id)?;

    let last_seen = replay_cursor(&headers, &query);

    // Restarted and evicted runs have no live stream. A published run still
    // in memory can also have an older prefix available only on disk.
    let Some(handle) = state
        .manager
        .get(&id)
        .filter(|run| !run.needs_recording(last_seen))
    else {
        return recorded_events(state, id, last_seen).await;
    };

    // Subscribe *before* snapshotting the backlog. In the other order, an event
    // emitted between the snapshot and the subscription is in neither - and on a
    // reconnect near the end of a run that lost event is typically
    // `report.generated` or `run.completed`, so the dashboard would sit at
    // "running" forever. Overlap is harmless: duplicates are dropped by sequence
    // number below, and the stream is idempotent per `seq`.
    let live = handle.subscribe();
    let backlog = handle.events_since(last_seen).ok_or_else(|| {
        ApiError::new(
            StatusCode::GONE,
            "replay_unavailable",
            "Events from that position are no longer buffered. Refetch the run instead of \
             resuming, so you do not silently miss events.",
        )
    })?;
    let highest_replayed = backlog.last().map(|e| e.seq).or(last_seen);
    let backlog_stream = tokio_stream::iter(backlog);
    let live_stream =
        contiguous(live).filter(move |event| highest_replayed.is_none_or(|seq| event.seq > seq));
    let stream = backlog_stream
        .chain(live_stream)
        .map(|envelope| Ok(sse_from(&envelope)));

    Ok(Sse::new(Box::pin(stream) as EventStream)
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response())
}

async fn serve_ui(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    // The shell itself is not secret; the API behind it is. Serving it
    // unauthenticated lets the page load and then exchange its bootstrap
    // token, which is the flow the UI is built around.
    let _ = (&state, &headers);
    ui::serve(uri.path())
}

/// Response headers applied to everything the agent serves.
async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    // A strict CSP: no external anything, no inline event handlers. The UI is
    // fully self-hosted, so nothing legitimate needs a wider policy. `connect-src
    // 'self'` also blocks a compromised script from exfiltrating results.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; font-src 'self'; connect-src 'self'; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    if let Ok(name) = header::HeaderName::from_bytes(b"permissions-policy") {
        headers.insert(
            name,
            HeaderValue::from_static(
                "camera=(), microphone=(), geolocation=(), interest-cohort=()",
            ),
        );
    }
    response
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disconnected_request_holds_the_slot_only_until_the_read_finishes() {
        use std::time::Duration;
        let (started, wait) = tokio::sync::oneshot::channel();
        let (release, finish) = std::sync::mpsc::channel();
        let first = tokio::spawn(recording_read(move || {
            let _ = started.send(());
            let _ = finish.recv_timeout(Duration::from_secs(10));
            Ok(())
        }));
        wait.await.unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert!(RECORDING_READ.try_acquire().is_err());
        // Unrelated work still has access to the blocking pool.
        assert_eq!(blocking(|| Ok(17)).await.unwrap(), 17);
        release.send(()).unwrap();
        assert_eq!(recording_read(|| Ok(23)).await.unwrap(), 23);
    }

    #[test]
    fn a_misspelled_limit_cannot_expand_the_workload() {
        for body in [
            r#"{"profile":"endurance","durationMinutes":2}"#,
            r#"{"profile":"standard","module":["cpu.mixed"]}"#,
            r#"{"profile":"quick","moduless":[]}"#,
            r#"{"profile":"quick","profile":"standard"}"#,
            r#"{"profile":"endurance","duration_minutes":"2"}"#,
            r#"{"profile":"standard","force":true,"network":false}"#,
        ] {
            assert!(
                serde_json::from_str::<CreateRunRequest>(body).is_err(),
                "{body}"
            );
        }
        let request: CreateRunRequest = serde_json::from_str(
            r#"{"profile":"endurance","duration_minutes":2,"modules":["cpu.mixed"]}"#,
        )
        .unwrap();
        assert_eq!(request.duration_minutes, Some(2));
        assert_eq!(request.modules.unwrap(), ["cpu.mixed"]);
        assert!(!request.force);
        for body in [
            "{}",
            r#"{"profile":"standard_local"}"#,
            r#"{"profile":"quick","force":false,"duration_minutes":null}"#,
        ] {
            assert!(serde_json::from_str::<CreateRunRequest>(body).is_ok());
        }
    }

    #[tokio::test]
    async fn lag_ends_the_stream_before_any_gap_is_sent() {
        let (sender, receiver) = tokio::sync::broadcast::channel(1);
        let mut stream = contiguous(receiver);
        sender.send(0).unwrap();
        assert_eq!(stream.next().await, Some(0));
        sender.send(1).unwrap();
        sender.send(2).unwrap();
        drop(sender);
        assert_eq!(stream.next().await, None);
        assert_eq!(stream.next().await, None);
    }

    fn token() -> AccessToken {
        AccessToken::configured("a".repeat(64)).expect("valid test bearer")
    }

    fn session() -> AccessToken {
        AccessToken::configured("c".repeat(64)).expect("valid test session")
    }

    fn headers_with(name: header::HeaderName, value: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(value) {
            map.insert(name, v);
        }
        map
    }

    #[test]
    fn bearer_header_grants_mutating_access() {
        let token = token();
        let headers = headers_with(header::AUTHORIZATION, &format!("Bearer {}", token.expose()));
        assert_eq!(
            authenticate(&headers, None, &token, &session()),
            Some(Auth::Header)
        );
    }

    #[test]
    fn cookie_grants_only_read_access() {
        let token = token();
        let headers = headers_with(
            header::COOKIE,
            &format!("{}={}", session_cookie_name(&session()), session().expose()),
        );
        assert_eq!(
            authenticate(&headers, None, &token, &session()),
            Some(Auth::Ambient)
        );
        let forged = headers_with(
            header::AUTHORIZATION,
            &format!("Bearer {}", session().expose()),
        );
        assert_eq!(authenticate(&forged, None, &token, &session()), None);
        let wrong_cookie = headers_with(
            header::COOKIE,
            &format!("{}={}", session_cookie_name(&session()), token.expose()),
        );
        assert_eq!(authenticate(&wrong_cookie, None, &token, &session()), None);
    }

    #[test]
    fn two_agents_on_one_host_keep_separate_browser_sessions() {
        let other = AccessToken::configured("d".repeat(64)).expect("valid test session");
        let names = [&session(), &other].map(session_cookie_name);
        assert_ne!(names[0], names[1]);
        assert!(!names[0].contains(&session().expose()[..12]));
        // A browser sends both, whichever port it is talking to.
        let jar = headers_with(
            header::COOKIE,
            &format!(
                "{}={}; {}={}",
                names[0],
                session().expose(),
                names[1],
                other.expose()
            ),
        );
        for own in [&session(), &other] {
            assert_eq!(authenticate(&jar, None, &token(), own), Some(Auth::Ambient));
        }
        let foreign = headers_with(header::COOKIE, &format!("{}={}", names[1], other.expose()));
        assert_eq!(authenticate(&foreign, None, &token(), &session()), None);
    }

    /// A stalled browser must not hold up the run, exhaust memory or be shown
    /// a stream with a hole in it. It is cut off and told to refetch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_consumer_that_stops_reading_is_cut_off_without_a_gap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Well beyond the replay buffer plus what the kernel holds in transit.
        const EVENTS: usize = 4 * crate::runner::REPLAY_BUFFER;

        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), Arc::new(key)));
        let run = manager.open_test_run();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(AppState {
            manager,
            token: token(),
            session: session(),
            loopback_only: true,
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let open = |after: Option<u64>| {
            let resume = after.map_or(String::new(), |seq| format!("Last-Event-ID: {seq}\r\n"));
            let request = format!(
                "GET /api/v1/runs/{}/events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Authorization: Bearer {}\r\n{resume}\r\n",
                run.id,
                token().expose()
            );
            async move {
                let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                stream
            }
        };

        run.emit_test_events(1);
        let mut slow = open(None).await;
        let mut received = vec![0; 1024];
        let first = slow.read(&mut received).await.unwrap();
        received.truncate(first);
        assert!(received.starts_with(b"HTTP/1.1 200"));
        // Not one byte is read while these are published.
        run.emit_test_events(EVENTS);
        let rest = slow.read_to_end(&mut received);
        let limit = std::time::Duration::from_secs(30);
        tokio::time::timeout(limit, rest).await.unwrap().unwrap();

        let text = String::from_utf8(received).unwrap();
        let seen: Vec<u64> = text
            .lines()
            .filter_map(|line| line.strip_prefix("id: ")?.trim().parse().ok())
            .collect();
        let last = *seen.last().unwrap();
        assert_eq!(seen, (0..=last).collect::<Vec<_>>());
        assert!(last < EVENTS as u64, "the slow consumer was never cut off");

        let mut answer = Vec::new();
        let mut resumed = open(Some(last)).await;
        resumed.read_to_end(&mut answer).await.unwrap();
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 410"), "{answer}");
        assert!(answer.contains("replay_unavailable"));

        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stored_service_diagnostics_block_raw_download_and_all_replay_cursors() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key =
            Arc::new(darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap());
        crate::config::mark_state_dir(&dir).unwrap();
        let current = RunManager::new(dir.clone(), key.clone());
        let id = current.publish_test_run(0);
        let mut bundle = current.get(&id).unwrap().bundle().unwrap().clone();
        let module = &mut bundle.modules[0];
        module.module.id = darcbench_protocol::ModuleId::new("database.cache").unwrap();
        module.error = Some("the container was still not serving after 60s, so nothing was measured. It said: private-marker".into());
        bundle.sign(&key).unwrap();
        let file = current.run_dir(&id).join("bundle.json");
        let original = serde_json::to_vec(&bundle).unwrap();
        std::fs::write(&file, &original).unwrap();
        drop(current);
        let state = AppState {
            manager: Arc::new(RunManager::new(dir.clone(), key)),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        for error in [
            bundle_bytes(&state, &id).err(),
            recorded_events(state.clone(), id.clone(), None).await.err(),
            recorded_events(state, id, Some(u64::MAX)).await.err(),
        ] {
            let error = error.unwrap();
            assert_eq!(error.status, StatusCode::CONFLICT);
            assert_eq!(error.code, "legacy_private_diagnostic");
            assert!(!error.message.contains("private-marker"));
        }
        assert_eq!(std::fs::read(file).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn bundle_and_report_responses_survive_eviction_and_restart() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key =
            Arc::new(darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap());
        crate::config::mark_state_dir(&dir).unwrap();
        let current = Arc::new(RunManager::new(dir.clone(), key.clone()));
        let id = current.publish_test_run(0);
        let run = current.get(&id).unwrap();
        let bundle = run.bundle().unwrap();
        let json = serde_json::to_vec(&serde_json::to_value(bundle).unwrap()).unwrap();
        let html = darcbench_report::html::render(bundle);
        let restarted = Arc::new(RunManager::new(dir.clone(), key));
        assert!(restarted.get(&id).is_none());
        let auth = || {
            headers_with(
                header::AUTHORIZATION,
                &format!("Bearer {}", token().expose()),
            )
        };
        let query = || {
            Query(TokenQuery {
                token: None,
                last_event_id: None,
            })
        };
        let path = || Path(id.to_string());
        let score_query = || {
            Query(
                serde_json::from_value(serde_json::json!({
                    "digest":bundle.digest().unwrap()
                }))
                .unwrap(),
            )
        };
        for (manager, cached) in [
            (current.clone(), true),
            (current, false),
            (restarted.clone(), false),
        ] {
            if !cached {
                manager.trim_test_cache(0);
            }
            assert_eq!(manager.get(&id).is_some(), cached);
            let state = AppState {
                manager,
                token: token(),
                session: session(),
                loopback_only: true,
            };
            let Json(detail) = get_run(State(state.clone()), auth(), path(), query())
                .await
                .unwrap();
            assert_eq!(detail["summary"]["run_id"], id.as_str());
            assert_eq!(detail["last_seq"].is_null(), !cached);
            let Json(list) = merged_runs(&state).unwrap();
            assert_eq!(list["runs"].as_array().unwrap().len(), 1);
            assert_eq!(list["runs"][0], detail["summary"]);
            let finished = cancel_run(State(state.clone()), auth(), path(), query())
                .await
                .unwrap_err();
            assert_eq!(finished.status, StatusCode::CONFLICT);
            let response = get_bundle(State(state.clone()), auth(), path(), query())
                .await
                .unwrap();
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let body = axum::body::to_bytes(response.into_body(), 2 << 20)
                .await
                .unwrap();
            assert_eq!(body, json);
            darcbench_report::Bundle::from_json(&body)
                .unwrap()
                .verify_signature()
                .unwrap();
            // This fixture has a signed bundle but no terminal events.
            // The HTML is still available. A score projection needs both.
            for (headers, selection, status) in [
                (HeaderMap::new(), score_query(), StatusCode::UNAUTHORIZED),
                (
                    auth(),
                    Query(review::ScoreQuery::default()),
                    StatusCode::BAD_REQUEST,
                ),
                (auth(), score_query(), StatusCode::CONFLICT),
            ] {
                let error = review::get_sheet(
                    State(state.clone()),
                    headers.clone(),
                    path(),
                    selection.clone(),
                )
                .await
                .unwrap_err();
                assert_eq!(error.status, status);
                let error = review::get_score(State(state.clone()), headers, path(), selection)
                    .await
                    .unwrap_err();
                assert_eq!(error.status, status);
            }
            let response = get_report(State(state), auth(), path(), query())
                .await
                .unwrap();
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/html; charset=utf-8"
            );
            let body = axum::body::to_bytes(response.into_body(), 2 << 20)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), html.as_bytes());
        }
        let mut altered = bundle.clone();
        altered.run.duration_ms += 1;
        std::fs::write(
            restarted.run_dir(&id).join("bundle.json"),
            serde_json::to_vec(&altered).unwrap(),
        )
        .unwrap();
        let state = AppState {
            manager: restarted,
            token: token(),
            session: session(),
            loopback_only: true,
        };
        for error in [
            get_bundle(State(state.clone()), auth(), path(), query())
                .await
                .err(),
            review::get_score(State(state.clone()), auth(), path(), score_query())
                .await
                .err(),
            review::get_sheet(State(state.clone()), auth(), path(), score_query())
                .await
                .err(),
            get_report(State(state), auth(), path(), query())
                .await
                .err(),
        ] {
            assert_eq!(error.unwrap().status, StatusCode::NOT_FOUND);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn published_runs_can_resume_before_the_live_window_without_a_restart() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap();
        crate::config::mark_state_dir(&dir).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), Arc::new(key)));
        let id = manager.publish_short_window().await;
        let handle = manager.get(&id).unwrap();
        let last = handle.events_since(None).unwrap().last().unwrap().seq;
        assert!(last >= 3 && handle.events_since(Some(0)).is_none());
        assert!(!handle.needs_recording(Some(last - 2)));
        let state = AppState {
            manager,
            token: token(),
            session: session(),
            loopback_only: true,
        };
        for cached in [true, false] {
            if !cached {
                state.manager.trim_test_cache(0);
                assert!(state.manager.get(&id).is_none());
            }
            for after in [
                None,
                Some(0),
                Some(last - 3),
                Some(last - 2),
                Some(last),
                Some(u64::MAX),
            ] {
                let headers = headers_with(
                    header::AUTHORIZATION,
                    &format!("Bearer {}", token().expose()),
                );
                let query = TokenQuery {
                    token: None,
                    last_event_id: after,
                };
                let response = stream_events(
                    State(state.clone()),
                    headers,
                    Path(id.to_string()),
                    Query(query),
                )
                .await
                .unwrap();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let seq: Vec<_> = std::str::from_utf8(&body)
                    .unwrap()
                    .lines()
                    .filter_map(|line| line.strip_prefix("id: ")?.parse::<u64>().ok())
                    .collect();
                assert!(seq
                    .into_iter()
                    .eq((0..=last).filter(|i| after.is_none_or(|n| *i > n))));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn recording_checks_disk_even_for_a_buffered_tail_and_never_joins_a_live_run() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap();
        crate::config::mark_state_dir(&dir).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), Arc::new(key)));
        let id = manager.publish_short_window().await;
        let active = manager.open_test_run();
        let handle = manager.get(&id).unwrap();
        let last = handle.events_since(None).unwrap().last().unwrap().seq;
        let state = AppState {
            manager: manager.clone(),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        let fetch = |id: &RunId, headers, after| {
            stream_recording(
                State(state.clone()),
                headers,
                Path(id.to_string()),
                Query(TokenQuery {
                    token: None,
                    last_event_id: after,
                }),
            )
        };
        let review = |id: &RunId, headers| {
            review::get_review(
                State(state.clone()),
                headers,
                Path(id.to_string()),
                Query(TokenQuery::default()),
            )
        };
        let cookie = || {
            headers_with(
                header::COOKIE,
                &format!(
                    "{}={}",
                    session_cookie_name(&state.session),
                    state.session.expose()
                ),
            )
        };
        assert_eq!(
            review(&id, HeaderMap::new()).await.err().unwrap().status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            review(&active.id, cookie()).await.err().unwrap().status,
            StatusCode::NOT_FOUND
        );
        let response = review(&id, cookie()).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let projection: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(projection["schema"], "darcbench.review/1");
        assert_eq!(projection["run_id"], id.as_str());
        assert_eq!(projection["events"], last + 1);
        assert_eq!(projection["local_verdict"], "invalid");
        assert_eq!(projection["preflight"]["passed"], false);
        assert_eq!(projection["metrics"], 0);
        assert_eq!(projection["results"], serde_json::json!([]));
        assert_eq!(projection["score_reproduced"], true);
        assert!(projection.get("environment").is_none());
        assert!(projection.get("scores").is_none());
        assert_eq!(
            fetch(&id, HeaderMap::new(), None)
                .await
                .err()
                .unwrap()
                .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            fetch(&active.id, cookie(), None)
                .await
                .err()
                .unwrap()
                .status,
            StatusCode::NOT_FOUND
        );
        for after in [None, Some(last - 2), Some(last)] {
            let response = fetch(&id, cookie(), after).await.unwrap();
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let seq = std::str::from_utf8(&body)
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("id: ")?.parse::<u64>().ok());
            assert!(seq.eq((0..=last).filter(|i| after.is_none_or(|n| *i > n))));
        }
        std::fs::write(manager.run_dir(&id).join("events.ndjson"), b"partial").unwrap();
        assert!(!handle.needs_recording(Some(last - 2)));
        let error = fetch(&id, cookie(), Some(last - 2)).await.err().unwrap();
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.code, "event_log_unreadable");
        let failure = review(&id, cookie()).await.err().unwrap();
        assert_eq!(failure.status, StatusCode::CONFLICT);
        assert_eq!(failure.code, "review_unavailable");
        std::fs::write(manager.run_dir(&id).join("bundle.json"), b"partial").unwrap();
        let unknown = fetch(&id, cookie(), Some(last - 2)).await.err().unwrap();
        assert_eq!(unknown.status, StatusCode::NOT_FOUND);
        assert_eq!(unknown.code, "unknown_run");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn saved_replay_matches_the_wire_and_stops_before_a_replaced_batch() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap();
        crate::config::mark_state_dir(&dir).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), Arc::new(key)));
        let id = manager.publish_large_test_log().await;
        let path = manager.run_dir(&id).join("events.ndjson");
        let text = std::fs::read_to_string(&path).unwrap();
        let bundle = manager.stored_bundle(&id).unwrap();
        let expected = darcbench_report::event_log::verify(&bundle, &text)
            .unwrap()
            .events;
        let state = AppState {
            manager: manager.clone(),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        for after in [None, Some(0), Some(1), Some(u64::MAX)] {
            let query = TokenQuery {
                token: None,
                last_event_id: after,
            };
            let headers = headers_with(
                header::AUTHORIZATION,
                &format!("Bearer {}", token().expose()),
            );
            let response = stream_events(
                State(state.clone()),
                headers,
                Path(id.to_string()),
                Query(query),
            )
            .await
            .unwrap();
            let actual = axum::body::to_bytes(response.into_body(), 2 << 20)
                .await
                .unwrap();
            let frames = expected
                .iter()
                .filter(|e| after.is_none_or(|n| e.seq > n))
                .map(|e| Ok::<_, std::convert::Infallible>(sse_from(e)))
                .collect::<Vec<_>>();
            let reference = Sse::new(tokio_stream::iter(frames)).into_response();
            assert_eq!(
                actual,
                axum::body::to_bytes(reference.into_body(), 2 << 20)
                    .await
                    .unwrap()
            );
        }
        let mut initial = manager.stored_replay(&id, None).unwrap();
        std::fs::write(&path, format!("{text}\nextra\n")).unwrap();
        let mut replayed = Vec::new();
        while let Some(batch) = initial.next_batch(|seq, _, _| seq).unwrap() {
            replayed.extend(batch);
        }
        assert!(replayed.iter().copied().eq(expected.iter().map(|e| e.seq)));
        assert!(matches!(
            manager.stored_replay(&id, None),
            Err(StoredReplayError::LogUnavailable)
        ));
        std::fs::write(&path, &text).unwrap();
        let new_stream = || {
            replay::StoredEvents::new(manager.stored_replay(&id, None).unwrap(), manager.clone())
        };
        let mut paused = new_stream();
        assert!(paused.next().await.is_some());
        // No lock while the client stalls. A new run preempts the next
        // read. Releasing the run cannot resurrect the interrupted stream.
        let lease = crate::artifacts::operation_lock(&dir).unwrap();
        assert!(paused.next().await.is_none());
        drop(lease);
        assert!(paused.next().await.is_none());
        let mut stream = new_stream();
        // The second record exceeds one batch. A stalled client must not
        // trigger a read of that record or get any frame after the change.
        assert!(stream.next().await.is_some());
        let changed = text.replacen("xxxxxxxx", "yyyyyyyy", 1);
        assert_ne!(text, changed);
        std::fs::write(&path, changed).unwrap();
        assert!(stream.next().await.is_none());
        assert!(stream.next().await.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn reconnect_finds_unsaved_bundles_without_mixing_them_into_history() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key =
            Arc::new(darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap());
        crate::config::mark_state_dir(&dir).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), key.clone()));
        let runs = dir.join("runs");
        if runs.is_dir() {
            std::fs::remove_dir(&runs).unwrap();
        }
        crate::artifacts::write_new(&runs, b"sentinel").unwrap();
        let first = manager.publish_short_window().await;
        let second = manager.publish_short_window().await;
        assert_eq!(std::fs::read(&runs).unwrap(), b"sentinel");
        std::fs::remove_file(&runs).unwrap();
        let saved = manager.publish_short_window().await;
        manager.trim_test_cache(0);
        let state = AppState {
            manager: manager.clone(),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        let list = |view: &str, headers| {
            let query = Query::try_from_uri(&format!("/?view={view}").parse().unwrap()).unwrap();
            history::list(State(state.clone()), headers, query)
        };
        let auth = || {
            headers_with(
                header::AUTHORIZATION,
                &format!("Bearer {}", token().expose()),
            )
        };
        assert_eq!(
            list("active", HeaderMap::new()).await.unwrap_err().status,
            StatusCode::UNAUTHORIZED
        );
        let idle = list("active", auth()).await.unwrap().0;
        assert_eq!(idle["runs"], serde_json::json!([]));
        assert_eq!(idle["unsaved_run_ids"], serde_json::json!([second, first]));
        let history = list("saved", auth()).await.unwrap().0;
        assert_eq!(history["runs"].as_array().unwrap().len(), 1);
        assert_eq!(history["runs"][0]["run_id"], saved.as_str());
        assert!(history.get("unsaved_run_ids").is_none());
        for id in [&first, &second] {
            let bytes = bundle_bytes(&state, id).unwrap();
            let bundle: darcbench_report::Bundle = serde_json::from_slice(&bytes).unwrap();
            bundle.verify_signature().unwrap();
            assert_eq!(bundle.run.state, darcbench_protocol::RunState::Failed);
            assert!(!bundle.source_allows_scores());
            assert!(!manager.run_dir(id).exists());
        }
        let active = manager.open_test_run();
        let lease = crate::artifacts::operation_lock(&dir).unwrap();
        let busy = list("active", auth()).await.unwrap().0;
        assert_eq!(busy["runs"][0]["run_id"], active.id.as_str());
        assert_eq!(busy["unsaved_run_ids"], idle["unsaved_run_ids"]);
        assert_eq!(bundle_bytes(&state, &first).unwrap_err().code, "state_busy");
        drop(lease);
        let restarted = RunManager::new(dir.clone(), key);
        assert!(restarted.live_overview().1.is_empty());
        assert!(restarted.stored_bundle(&first).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn history_work_yields_to_measurements_without_disabling_live_controls() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap();
        crate::config::mark_state_dir(&dir).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), Arc::new(key)));
        let id = manager.publish_short_window().await;
        let active = manager.open_test_run();
        let request = || {
            State(AppState {
                manager: manager.clone(),
                token: token(),
                session: session(),
                loopback_only: true,
            })
        };
        let auth = || {
            headers_with(
                header::AUTHORIZATION,
                &format!("Bearer {}", token().expose()),
            )
        };
        let path = || Path(id.to_string());
        let live = || Path(active.id.to_string());
        let query = || Query(TokenQuery::default());
        let lease = crate::artifacts::operation_lock(&dir).unwrap();
        let failures = [
            review::get_review(request(), auth(), path(), query())
                .await
                .err(),
            stream_recording(request(), auth(), path(), query())
                .await
                .err(),
            stream_events(request(), auth(), path(), query())
                .await
                .err(),
            get_bundle(request(), auth(), path(), query()).await.err(),
            get_report(request(), auth(), path(), query()).await.err(),
            compare_runs(
                request(),
                auth(),
                Path((id.to_string(), id.to_string())),
                query(),
            )
            .await
            .err(),
        ];
        for failure in failures {
            let error = failure.unwrap();
            assert_eq!(error.status, StatusCode::CONFLICT);
            assert_eq!(error.code, "state_busy");
            assert!(error.detail.is_none());
        }
        let anonymous = review::get_review(request(), HeaderMap::new(), path(), query())
            .await
            .err()
            .unwrap();
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
        assert!(list_runs(request(), auth(), query()).await.is_ok());
        let active_list = history::list(
            request(),
            auth(),
            Query::try_from_uri(&"/?view=active".parse().unwrap()).unwrap(),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(active_list["runs"].as_array().unwrap().len(), 1);
        assert_eq!(active_list["runs"][0]["run_id"], active.id.as_str());
        let saved = history::list(
            request(),
            auth(),
            Query::try_from_uri(&"/?view=saved".parse().unwrap()).unwrap(),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(saved["runs"].as_array().unwrap().len(), 1);
        assert_eq!(saved["runs"][0]["run_id"], id.as_str());
        for args in [
            "view=saved&limit=0",
            "view=saved&limit=201",
            "view=saved&limit=01",
            "view=saved&limit=%2B1",
            "view=saved&after=invalid",
            "view=active&limit=4",
            "after=invalid",
            "limit=100",
            "view=unknown",
        ] {
            let input = || Query::try_from_uri(&format!("/?{args}").parse().unwrap()).unwrap();
            assert_eq!(
                history::list(request(), auth(), input())
                    .await
                    .err()
                    .unwrap()
                    .code,
                "invalid_page"
            );
            assert_eq!(
                history::list(request(), HeaderMap::new(), input())
                    .await
                    .err()
                    .unwrap()
                    .status,
                StatusCode::UNAUTHORIZED
            );
        }
        assert!(get_run(request(), auth(), live(), query()).await.is_ok());
        assert!(stream_events(request(), auth(), live(), query())
            .await
            .is_ok());
        let incomplete = get_bundle(request(), auth(), live(), query())
            .await
            .err()
            .unwrap();
        assert_eq!(incomplete.code, "run_incomplete");
        assert!(cancel_run(request(), auth(), live(), query()).await.is_ok());
        drop(lease);
        assert!(review::get_review(request(), auth(), path(), query())
            .await
            .is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn replacing_a_bundle_hides_both_live_and_indexed_summaries_until_reconciliation() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap();
        crate::config::mark_state_dir(&dir).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), Arc::new(key)));
        let id = manager.publish_test_run(0);
        let state = AppState {
            manager: manager.clone(),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        let auth = || {
            headers_with(
                header::AUTHORIZATION,
                &format!("Bearer {}", token().expose()),
            )
        };
        let query = || Query(TokenQuery::default());
        let path = manager.run_dir(&id).join("bundle.json");
        let original = std::fs::read(&path).unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        let pending = path.with_file_name("pending");
        // Same content, size and mtime, different inode. Never infer a
        // verified result for a replacement from a cached summary.
        crate::artifacts::write_new(&pending, &original).unwrap();
        std::fs::File::open(&pending)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(manager.get(&id).is_some());
        std::fs::rename(&pending, &path).unwrap();
        assert!(manager.get(&id).is_none());
        for visible in [false, true] {
            if visible {
                manager.reconcile_index();
            }
            let all = list_runs(State(state.clone()), auth(), query())
                .await
                .unwrap()
                .0;
            let page = history::list(
                State(state.clone()),
                auth(),
                Query::try_from_uri(&"/?view=saved".parse().unwrap()).unwrap(),
            )
            .await
            .unwrap()
            .0;
            assert_eq!(all["runs"].as_array().unwrap().len(), usize::from(visible));
            assert_eq!(page["runs"], all["runs"]);
            assert_eq!(page["skipped"], usize::from(!visible));
            assert!(page["next"].is_null());
            let detail = get_run(State(state.clone()), auth(), Path(id.to_string()), query()).await;
            if visible {
                assert_eq!(detail.unwrap().0["summary"], page["runs"][0]);
            } else {
                assert_eq!(detail.err().unwrap().status, StatusCode::NOT_FOUND);
            }
        }
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn prune_removes_published_runs_from_the_live_api() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = darcbench_report::AgentKey::load_or_create(&dir.join("agent.key")).unwrap();
        crate::config::mark_state_dir(&dir).unwrap();
        let manager = Arc::new(RunManager::new(dir.clone(), Arc::new(key)));
        let old = manager.publish_test_run(60);
        let newest = manager.publish_test_run(0);
        assert!(manager.get(&old).is_some());
        let state = AppState {
            manager: manager.clone(),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        let request = || State(state.clone());
        let auth = || {
            headers_with(
                header::AUTHORIZATION,
                &format!("Bearer {}", token().expose()),
            )
        };
        let path = || Path(old.to_string());
        let query = || Query(TokenQuery::default());
        let policy = crate::index::RetentionPolicy {
            keep_last: Some(1),
            older_than_days: None,
        };
        // Nothing is left to cancel, and saying otherwise would be a lie.
        let refused = cancel_run(request(), auth(), path(), query()).await.err();
        assert_eq!(refused.map(|e| e.status), Some(StatusCode::CONFLICT));
        // An independent index models a separate CLI while serve keeps a
        // stale cached row as well as a terminal handle.
        let other = crate::index::RunIndex::in_memory().unwrap();
        other.reconcile(&dir.join("runs")).unwrap();
        let outcome = other.prune(&dir.join("runs"), policy, false).unwrap();
        assert_eq!(outcome.removed, [old.to_string()]);
        assert!(manager.index().get(old.as_str()).unwrap().is_some());
        assert!(!manager.run_dir(&old).exists());
        let statuses = [
            get_run(request(), auth(), path(), query()).await.err(),
            get_bundle(request(), auth(), path(), query()).await.err(),
            get_report(request(), auth(), path(), query()).await.err(),
            stream_events(request(), auth(), path(), query())
                .await
                .err(),
            cancel_run(request(), auth(), path(), query()).await.err(),
        ]
        .map(|e| e.map(|e| e.status));
        let list = list_runs(request(), auth(), query()).await.unwrap().0;
        let saved = history::list(
            request(),
            auth(),
            Query::try_from_uri(&"/?view=saved".parse().unwrap()).unwrap(),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(saved["skipped"], 1);
        assert_eq!(saved["runs"].as_array().unwrap().len(), 1);
        assert_eq!(saved["runs"][0]["run_id"], newest.as_str());
        assert!(saved["next"].is_null());
        assert!(manager.get(&newest).is_some());
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(statuses, [Some(StatusCode::NOT_FOUND); 5]);
        assert_eq!(list["runs"].as_array().unwrap().len(), 1);
        assert_eq!(list["runs"][0]["run_id"], newest.as_str());
    }

    #[tokio::test]
    async fn a_proxy_session_cookie_is_read_only_and_scoped_to_a_valid_prefix() {
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&dir).unwrap();
        let state = AppState {
            manager: Arc::new(RunManager::new(
                dir.clone(),
                Arc::new(darcbench_report::AgentKey::generate().unwrap()),
            )),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        for prefix in ["/", "/darcbench/", "/servers/test/"] {
            let mut headers = headers_with(
                header::AUTHORIZATION,
                &format!("Bearer {}", token().expose()),
            );
            headers.insert("x-forwarded-prefix", HeaderValue::from_str(prefix).unwrap());
            headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
            let response =
                create_session(State(state.clone()), headers, Query(TokenQuery::default()))
                    .await
                    .unwrap();
            let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
            assert!(cookie.contains(&format!("Path={prefix};")));
            assert!(cookie.contains(session().expose()));
            assert!(!cookie.contains(token().expose()));
            assert!(
                cookie.contains("HttpOnly")
                    && cookie.contains("SameSite=Strict")
                    && cookie.contains("Secure")
            );
        }
        let mut headers = headers_with(
            header::AUTHORIZATION,
            &format!("Bearer {}", token().expose()),
        );
        headers.insert(
            "x-forwarded-prefix",
            HeaderValue::from_static("/bad; Domain=example.org"),
        );
        let error = create_session(State(state), headers, Query(TokenQuery::default()))
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn query_token_grants_only_read_access() {
        let token = token();
        assert_eq!(
            authenticate(&HeaderMap::new(), Some(token.expose()), &token, &session()),
            Some(Auth::Ambient)
        );
    }

    #[test]
    fn a_wrong_token_is_rejected_everywhere() {
        let token = token();
        let wrong = "b".repeat(64);
        assert_eq!(
            authenticate(
                &headers_with(header::AUTHORIZATION, &format!("Bearer {wrong}")),
                None,
                &token,
                &session()
            ),
            None
        );
        assert_eq!(
            authenticate(
                &headers_with(
                    header::COOKIE,
                    &format!("{}={wrong}", session_cookie_name(&session()))
                ),
                None,
                &token,
                &session()
            ),
            None
        );
        assert_eq!(
            authenticate(&HeaderMap::new(), Some(&wrong), &token, &session()),
            None
        );
        assert_eq!(
            authenticate(&HeaderMap::new(), None, &token, &session()),
            None
        );
    }

    #[test]
    fn malformed_authorization_schemes_are_rejected() {
        let token = token();
        for value in [
            token.expose().to_string(),
            format!("Basic {}", token.expose()),
            format!("bearer {}", token.expose()),
            "Bearer".to_string(),
        ] {
            assert_eq!(
                authenticate(
                    &headers_with(header::AUTHORIZATION, &value),
                    None,
                    &token,
                    &session()
                ),
                None,
                "`{value}` must not authenticate"
            );
        }
    }

    #[test]
    fn cookies_are_parsed_out_of_a_multi_value_header() {
        let token = token();
        let headers = headers_with(
            header::COOKIE,
            &format!(
                "other=1; {}={}; third=3",
                session_cookie_name(&session()),
                session().expose()
            ),
        );
        assert_eq!(
            authenticate(&headers, None, &token, &session()),
            Some(Auth::Ambient)
        );
    }

    /// The CSRF property, asserted directly: a browser can be made to send a
    /// cookie cross-site, but not a custom header. So cookie-authenticated
    /// mutation must be refused.
    #[test]
    fn cookie_auth_cannot_start_or_cancel_a_run() {
        let state = AppState {
            manager: Arc::new(RunManager::new(
                std::env::temp_dir().join("darcbench-authtest"),
                Arc::new(darcbench_report::AgentKey::generate().expect("keygen")),
            )),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        let cookie_headers = headers_with(
            header::COOKIE,
            &format!(
                "{}={}",
                session_cookie_name(&state.session),
                state.session.expose()
            ),
        );
        let query = TokenQuery::default();

        require(&cookie_headers, &query, &state, false).expect("reads are allowed");
        let error = require(&cookie_headers, &query, &state, true)
            .expect_err("mutation via cookie must be refused");
        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert_eq!(error.code, "csrf_protection");
    }

    #[test]
    fn query_token_cannot_start_a_run_either() {
        let state = AppState {
            manager: Arc::new(RunManager::new(
                std::env::temp_dir().join("darcbench-authtest2"),
                Arc::new(darcbench_report::AgentKey::generate().expect("keygen")),
            )),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        let query = TokenQuery {
            token: Some(state.token.expose().to_string()),
            last_event_id: None,
        };
        assert!(require(&HeaderMap::new(), &query, &state, true).is_err());
        assert!(require(&HeaderMap::new(), &query, &state, false).is_ok());
    }

    #[test]
    fn unauthenticated_requests_get_401_not_403() {
        let state = AppState {
            manager: Arc::new(RunManager::new(
                std::env::temp_dir().join("darcbench-authtest3"),
                Arc::new(darcbench_report::AgentKey::generate().expect("keygen")),
            )),
            token: token(),
            session: session(),
            loopback_only: true,
        };
        let error = require(&HeaderMap::new(), &TokenQuery::default(), &state, false)
            .expect_err("must reject");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn run_ids_from_the_path_are_validated_before_use() {
        assert!(parse_run_id("run_0123456789abcdef0123456789abcdef").is_ok());
        for evil in ["../../etc/passwd", "run_../..", "", "run_short"] {
            assert!(parse_run_id(evil).is_err(), "`{evil}` must be rejected");
        }
    }

    /// Regression: the cookie was marked `Secure` whenever the agent bound a
    /// non-loopback address, but the agent serves plain HTTP - so the browser
    /// discarded the cookie and the SSE stream, which can only authenticate by
    /// cookie, failed with 401 on every `--bind 0.0.0.0` deployment.
    #[test]
    fn secure_flag_follows_the_browser_connection_not_the_bind_address() {
        assert!(
            !request_is_over_tls(&HeaderMap::new()),
            "plain HTTP must not get Secure"
        );
        assert!(!request_is_over_tls(&headers_with(
            header::HeaderName::from_static("x-forwarded-proto"),
            "http"
        )));
        assert!(request_is_over_tls(&headers_with(
            header::HeaderName::from_static("x-forwarded-proto"),
            "https"
        )));
        // Casing and proxy chains are both real in the wild.
        assert!(request_is_over_tls(&headers_with(
            header::HeaderName::from_static("x-forwarded-proto"),
            "HTTPS"
        )));
        assert!(request_is_over_tls(&headers_with(
            header::HeaderName::from_static("x-forwarded-proto"),
            "https, http"
        )));
        assert!(!request_is_over_tls(&headers_with(
            header::HeaderName::from_static("x-forwarded-proto"),
            "http, https"
        )));
    }

    #[test]
    fn run_error_maps_to_a_stable_api_code() {
        let id = RunId::try_new().expect("id");
        let error: ApiError = RunError::AlreadyRunning(id).into();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(error.code, "run_in_progress");

        let error: ApiError = RunError::NoModules(Profile::WebOnly).into();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, "profile_unavailable");
    }
}
