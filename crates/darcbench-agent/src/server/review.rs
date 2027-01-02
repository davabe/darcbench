//! Compact, read-only history. All information comes from one authenticated
//! bundle and its entire checked log. The projection is not signed evidence.

use super::{parse_run_id, recording_read, require, ApiError, AppState, TokenQuery};
use crate::samples::{self, Selection};
use crate::summary::score;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use darcbench_protocol::{
    events::PreflightCompleted, metrics::ModuleStatus, Direction, Envelope, Event, Metric,
    ModuleRef, ModuleResult, Profile, ResultState, RunId, RunState, Timestamp,
};
use darcbench_report::{
    event_log::{ExternalActivity, ExternalThreshold, RecordingTail},
    AuthenticatedBundle, EvidenceCounts,
};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::{collections::HashMap, io::BufReader};

pub(super) async fn get_review(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    require(&headers, &query, &state, false)?;
    let id = parse_run_id(&run_id)?;
    read(state, id, View::Review).await
}

enum View {
    Review,
    Score(String),
    Sheet(String),
    Samples(Selection, u32, String),
    Peaks(ExternalThreshold, String),
}

fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

#[derive(Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ScoreQuery {
    digest: String,
}

pub(super) async fn get_score(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<ScoreQuery>,
) -> Result<Response, ApiError> {
    score_view(state, &headers, &run_id, query, View::Score).await
}

pub(super) async fn get_sheet(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<ScoreQuery>,
) -> Result<Response, ApiError> {
    score_view(state, &headers, &run_id, query, View::Sheet).await
}

async fn score_view(
    state: AppState,
    headers: &HeaderMap,
    run_id: &str,
    query: ScoreQuery,
    format: fn(String) -> View,
) -> Result<Response, ApiError> {
    require(headers, &TokenQuery::default(), &state, false)?;
    let id = parse_run_id(run_id)?;
    if !valid_digest(&query.digest) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_digest",
            "Supply the bundle digest from the saved review.",
        ));
    }
    read(state, id, format(query.digest)).await
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct SampleQuery {
    module: String,
    metric: String,
    cycle: Option<u32>,
    digest: String,
}

pub(super) async fn get_samples(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<SampleQuery>,
) -> Result<Response, ApiError> {
    // A new read endpoint needs only a header or the dashboard's session.
    require(&headers, &TokenQuery::default(), &state, false)?;
    let id = parse_run_id(&run_id)?;
    let invalid = || {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_series",
            "Supply a module, metric, cycle and digest from the saved review.",
        )
    };
    let selection = Selection::new(&query.module, &query.metric).ok_or_else(invalid)?;
    let cycle = query.cycle.ok_or_else(invalid)?;
    if !valid_digest(&query.digest) {
        return Err(invalid());
    }
    read(state, id, View::Samples(selection, cycle, query.digest)).await
}

#[derive(Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct PeaksQuery {
    digest: String,
    above: String,
}

impl PeaksQuery {
    fn validate(self) -> Result<View, ApiError> {
        if let Ok(threshold) = self.above.parse::<ExternalThreshold>() {
            if valid_digest(&self.digest) {
                return Ok(View::Peaks(threshold, self.digest));
            }
        }
        Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_peaks",
            "Supply the saved review digest and a percentage from 0 to 100.",
        ))
    }
}

pub(super) async fn get_peaks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<PeaksQuery>,
) -> Result<Response, ApiError> {
    require(&headers, &TokenQuery::default(), &state, false)?;
    let id = parse_run_id(&run_id)?;
    read(state, id, query.validate()?).await
}

#[derive(Serialize)]
struct Peaks<'a> {
    schema: &'static str,
    run_id: &'a RunId,
    bundle_digest: String,
    ticks: usize,
    duration_ms: u64,
    external_cpu: ExternalActivity,
}

fn peaks(
    bundle: &AuthenticatedBundle,
    events: impl std::io::BufRead,
    threshold: ExternalThreshold,
    digest: &str,
) -> Result<Vec<u8>, ApiError> {
    let check = bundle.verify_offline();
    if check.evidence.is_err()
        || check.score_card != Some(Ok(()))
        || check.recomputation_matched != Some(true)
    {
        return Err(unavailable());
    }
    let (verified, timeline) = bundle
        .recording_timeline_with_external_cpu(events, Some(threshold))
        .map_err(|_| unavailable())?;
    if verified.bundle_digest != digest {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "recording_changed",
            "The recording has changed. Reopen the saved result.",
        ));
    }
    let timeline = timeline.ok_or_else(unavailable)?;
    serde_json::to_vec(&Peaks {
        schema: "darcbench.peaks/1",
        run_id: &bundle.run.run_id,
        bundle_digest: verified.bundle_digest,
        ticks: timeline.ticks,
        duration_ms: timeline.duration_ms,
        external_cpu: timeline.external_cpu.ok_or_else(unavailable)?,
    })
    .map_err(|_| unavailable())
}

async fn read(state: AppState, id: RunId, view: View) -> Result<Response, ApiError> {
    let sheet = matches!(view, View::Sheet(_));
    let bytes = recording_read(move || {
        let _read = state.history_lock()?;
        let bundle = state
            .manager
            .stored_bundle(&id)
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown_run", "No such run."))?;
        let file = state.manager.stored_log(&id).map_err(|_| unavailable())?;
        if let View::Score(digest) | View::Sheet(digest) = &view {
            let result =
                score::read(&bundle, BufReader::new(file), Some(digest)).map_err(|error| {
                    match error {
                        score::Error::Recording => unavailable(),
                        score::Error::Changed => ApiError::new(
                            StatusCode::CONFLICT,
                            "recording_changed",
                            error.message(),
                        ),
                        score::Error::Invalid | score::Error::Unsupported => ApiError::new(
                            StatusCode::CONFLICT,
                            "score_unavailable",
                            error.message(),
                        ),
                    }
                })?;
            if sheet {
                return Ok(result.sheet().into_bytes());
            }
            return serde_json::to_vec(&result).map_err(|_| unavailable());
        }
        if let View::Peaks(threshold, digest) = &view {
            return peaks(&bundle, BufReader::new(file), *threshold, digest);
        }
        if let View::Samples(selection, cycle, digest) = view {
            let rows = samples::read(
                &bundle,
                BufReader::new(file),
                &selection,
                cycle,
                Some(&digest),
            )
            .map_err(|error| match error {
                samples::Error::Recording => unavailable(),
                samples::Error::Changed => {
                    ApiError::new(StatusCode::CONFLICT, "recording_changed", error.message())
                }
                samples::Error::Missing => {
                    ApiError::new(StatusCode::NOT_FOUND, "unknown_series", error.message())
                }
                samples::Error::Unsupported => {
                    ApiError::new(StatusCode::CONFLICT, "unsupported_series", error.message())
                }
            })?;
            return serde_json::to_vec(&rows).map_err(|_| unavailable());
        }
        let tail = bundle
            .recording_tail(BufReader::new(file))
            .map_err(|_| unavailable())?;
        encode(&bundle, &tail)
    })
    .await?;
    let content_type = if sheet {
        "text/html; charset=utf-8"
    } else {
        "application/json"
    };
    Ok(([(header::CONTENT_TYPE, content_type)], bytes).into_response())
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "review_unavailable",
        "Cannot reproduce this saved recording. Check the files locally.",
    )
}

#[derive(Serialize)]
struct Review<'a> {
    schema: &'static str,
    protocol: &'a str,
    run_id: &'a RunId,
    profile: Profile,
    agent_version: &'a str,
    scoring_model: &'a str,
    started_at: &'a Timestamp,
    state: RunState,
    duration_ms: u64,
    conditions: darcbench_report::RunConditions,
    recorded_verdict: ResultState,
    local_verdict: ResultState,
    evidence: EvidenceCounts,
    comparison_facts_checked: bool,
    score_reproduced: bool,
    telemetry_recomputed: bool,
    metrics: usize,
    events: usize,
    bundle_digest: &'a str,
    preflight: &'a Option<PreflightCompleted>,
    agent_rss_peak: Option<u64>,
    agent_rss_missing: bool,
    telemetry: &'a std::collections::VecDeque<Envelope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeline: &'a Option<darcbench_report::event_log::TelemetryTimeline>,
    milestones: Vec<Milestone<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_scaling: Option<darcbench_report::CpuScaling>,
    #[serde(skip_serializing_if = "Option::is_none")]
    variation: Option<darcbench_scoring::Variation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cycle_dips: Option<darcbench_report::CycleDips>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_plan: Option<darcbench_report::MemoryPlan>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    interrupted_attempts: Vec<darcbench_report::InterruptedAttempt>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    interrupted_streams: &'a [darcbench_report::event_log::InterruptedStream],
    results: Results<'a>,
}

fn encode(b: &AuthenticatedBundle, tail: &RecordingTail) -> Result<Vec<u8>, ApiError> {
    let check = b.verify_offline();
    let evidence = check.evidence.map_err(|_| unavailable())?;
    if check.score_card != Some(Ok(())) || check.recomputation_matched != Some(true) {
        return Err(unavailable());
    }
    // A short recording cannot furnish a three-cycle baseline. On longer
    // runs reuse one coverage check and one series pass for all three views.
    let (cpu_scaling, variation, cycle_dips) = if b
        .modules
        .iter()
        .any(|m| m.cycle as usize >= darcbench_report::reliability::MIN_CYCLES_FOR_DIPS - 1)
    {
        let d = darcbench_report::performance_diagnostics(b);
        (d.cpu_scaling, d.variation, d.cycle_dips)
    } else {
        (
            darcbench_report::cpu_scaling_diagnostics(b),
            darcbench_scoring::ScoringModel::for_version(&b.scores.scoring_model)
                .and_then(|m| m.variation(&b.modules)),
            None,
        )
    };
    let view = Review {
        schema: "darcbench.review/1",
        protocol: &b.meta.protocol,
        run_id: &b.run.run_id,
        profile: b.run.profile,
        agent_version: &b.meta.agent_version,
        scoring_model: &b.scores.scoring_model,
        started_at: &b.run.started_at,
        state: b.run.state,
        duration_ms: b.run.duration_ms,
        conditions: b.run.conditions(),
        recorded_verdict: b.verdict.state,
        local_verdict: check.verdict.state,
        evidence,
        comparison_facts_checked: evidence.comparison_facts_checked(),
        score_reproduced: true,
        telemetry_recomputed: tail.summary.telemetry_recomputed,
        metrics: b
            .modules
            .iter()
            .filter(|m| matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded))
            .map(|m| m.metrics.len())
            .sum(),
        events: tail.summary.events,
        bundle_digest: &tail.summary.bundle_digest,
        preflight: &tail.preflight,
        agent_rss_peak: tail.agent_rss_peak,
        agent_rss_missing: tail.agent_rss_missing,
        telemetry: &tail.telemetry,
        timeline: &tail.timeline,
        milestones: tail.milestones.iter().map(Milestone).collect(),
        cpu_scaling,
        interrupted_attempts: darcbench_report::interrupted_attempts(b),
        interrupted_streams: &tail.summary.interrupted_streams,
        variation,
        cycle_dips,
        memory_plan: darcbench_report::MemoryPlan::common(&b.modules),
        results: Results(&b.modules),
    };
    serde_json::to_vec(&view).map_err(|_| unavailable())
}

/// A module log line needs only its name and status. Never duplicate all
/// observations and calibration traces in the recent event list.
struct Milestone<'a>(&'a Envelope);

impl Serialize for Milestone<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let e = self.0;
        if let Event::ModuleFailed(m) = &e.event {
            if darcbench_report::bundle::legacy_container_diagnostic(m.module.id.as_str(), &m.error)
            {
                let mut projected = e.clone();
                if let Event::ModuleFailed(failure) = &mut projected.event {
                    failure.error =
                        "Private container diagnostic withheld. Verify the original locally."
                            .into();
                }
                return projected.serialize(s);
            }
        }
        if let Event::ModuleCompleted(m) = &e.event {
            return serde_json::json!({
                "run_id": e.run_id, "protocol": e.protocol, "seq": e.seq, "type": e.kind(), "result": {
                    "module": m.result.module, "status": m.result.status,
                },
            })
            .serialize(s);
        }
        e.serialize(s)
    }
}

#[derive(Serialize)]
struct Estimate<'a> {
    key: &'a str,
    direction: Direction,
    unit: &'a str,
    value: f64,
    summary: Summary,
}

#[derive(Serialize)]
struct Summary {
    n: usize,
    cv: Option<f64>,
    ci95: Option<(f64, f64)>,
}

impl<'a> From<&'a Metric> for Estimate<'a> {
    fn from(m: &'a Metric) -> Self {
        Self {
            key: &m.key,
            direction: m.direction,
            unit: &m.unit,
            value: m.value,
            summary: Summary {
                n: m.summary.n,
                cv: m.summary.cv,
                ci95: m.summary.ci95,
            },
        }
    }
}

#[derive(Serialize)]
struct Cycle<'a> {
    module: &'a ModuleRef,
    cycle: u32,
    status: ModuleStatus,
    settings: &'static str,
    metrics: Vec<Estimate<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    web_capacity: Option<darcbench_report::WebCapacity>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pgbench_timing: Vec<darcbench_report::PgbenchTiming>,
}

// Keep in sync with measurements.ts. Compare the values here to avoid
// returning any module context, including filesystem and mount details.
// A single change anywhere excludes this module from descriptive drift.
// Full comparison coverage is a separate, stronger signed-evidence check.
#[derive(PartialEq)]
struct Settings<'a>(&'a str, [Option<&'a Value>; 15]);

fn settings(m: &ModuleResult) -> Settings<'_> {
    let ctx = |k: &str| m.context.get(k).filter(|v| !v.is_null());
    let plan = |k: &str| ctx("plan")?.get(k).filter(|v| !v.is_null());
    Settings(
        &m.module.version,
        [
            ctx("threads"),
            ctx("calibration_policy"),
            ctx("isa_dispatch"),
            ctx("cache_domains"),
            plan("single_bytes"),
            plan("multi_bytes_per_thread"),
            plan("cache_bytes"),
            plan("llc_bytes"),
            plan("llc_assumed"),
            plan("l2_bytes"),
            plan("l2_assumed"),
            ctx("filesystem"),
            ctx("scratch_mount"),
            plan("fixture_bytes"),
            plan("direct_io"),
        ],
    )
}

struct Results<'a>(&'a [ModuleResult]);

impl Serialize for Results<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut first = HashMap::new();
        s.collect_seq(self.0.iter().filter_map(|m| {
            if !matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded) {
                return None;
            }
            let baseline = first
                .entry(m.module.id.as_str())
                .or_insert_with(|| settings(m));
            Some(Cycle {
                module: &m.module,
                cycle: m.cycle,
                status: m.status,
                settings: if settings(m) == *baseline {
                    "initial"
                } else {
                    "changed"
                },
                metrics: m.metrics.iter().map(Estimate::from).collect(),
                web_capacity: darcbench_report::web_capacity_diagnostics(m),
                pgbench_timing: darcbench_report::pgbench_timing_diagnostics(m),
            })
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_peak_query_needs_an_explicit_threshold_and_review_digest() {
        let digest = format!("sha256:{}", "b".repeat(64));
        for above in ["0", "0.125", "32", "100"] {
            let query: PeaksQuery =
                serde_json::from_value(json!({"digest":digest,"above":above})).unwrap();
            assert!(matches!(query.validate(), Ok(View::Peaks(_, d)) if d == digest));
        }
        for above in ["", "-1", "NaN", "+inf", "100.1", "0x10", "5%"] {
            let query: PeaksQuery =
                serde_json::from_value(json!({"digest":digest,"above":above})).unwrap();
            assert!(query.validate().is_err());
        }
        for malformed in [
            json!({"above":"4"}),
            json!({"digest":digest}),
            json!({"digest":"sha256:bad","above":"4"}),
        ] {
            let q: PeaksQuery = serde_json::from_value(malformed).unwrap();
            assert!(q.validate().is_err());
        }
        assert!(serde_json::from_value::<PeaksQuery>(
            json!({"digest":digest,"above":"4","token":"ignored"})
        )
        .is_err());
    }

    #[test]
    fn review_projects_legacy_failure_without_modifying_the_source() {
        let mut original = json!({
            "protocol":darcbench_protocol::PROTOCOL_VERSION,
            "run_id":RunId::try_new().unwrap(), "seq":8, "type":"module.failed",
            "module":{"id":"database.cache","version":"2.2.0"},
            "ts":Timestamp::now(),"mono_ms":7,"fatal":true,
            "error":"precondition not met: nothing was measured. It said: private-marker"
        });
        let event: Envelope = serde_json::from_value(original.clone()).unwrap();
        let mut visible = serde_json::to_value(Milestone(&event)).unwrap();
        assert_eq!(serde_json::to_value(event).unwrap(), original);
        assert!(visible["error"].as_str().unwrap().contains("withheld"));
        assert!(!visible.to_string().contains("private-marker"));
        visible["error"] = original["error"].clone();
        assert_eq!(visible, original);
        original["error"] = json!("detached launch failed with exit code 125");
        let current: Envelope = serde_json::from_value(original.clone()).unwrap();
        assert_eq!(serde_json::to_value(Milestone(&current)).unwrap(), original);
    }

    #[test]
    fn web_projection_reports_costs_without_the_attempt_log() {
        let mut module: ModuleResult = serde_json::from_value(json!({
            "module":{"id":"web.static","version":"2.2.0"},
            "status":"completed","cycle":0,
            "started_at":"2026-11-08T12:00:00Z","finished_at":"2026-11-08T12:00:09Z",
            "duration_ms":9000,"metrics":[],
            "context":{"connections":4,"measured_reps":1}
        }))
        .unwrap();
        let row = json!({"warmup":false,"window_ns":500_000_000u64,"seconds":0.5,
            "completed":2500,"errors":0,"process_cpu_ns":1_000_000_000u64,"process_cpu_pct":200.0});
        let mut warm = row.clone();
        warm["warmup"] = json!(true);
        let mut attempts = json!({});
        for key in [
            "requests.small_keepalive",
            "connections.plaintext",
            "connections.tls",
            "throughput.medium",
            "throughput.large",
        ] {
            attempts[key] = json!([warm, row]);
        }
        attempts["connections.tls"][1]["errors"] = json!(1);
        module.context.insert("capacity_attempts".into(), attempts);
        let project =
            |m: &ModuleResult| serde_json::to_value(Results(std::slice::from_ref(m))).unwrap();
        let rows = project(&module);
        let web = &rows[0]["web_capacity"];
        assert_eq!(web["connections"], 4);
        let shapes = web["shapes"].as_array().unwrap();
        assert_eq!(shapes.len(), 5);
        let large = shapes
            .iter()
            .find(|s| s["key"] == "throughput.large")
            .unwrap();
        assert_eq!(large["body_bytes"], 2_500 * 1_048_576u64);
        assert_eq!(large["cpu_us_per_success"], 400.0);
        assert!(shapes
            .iter()
            .find(|s| s["key"] == "connections.tls")
            .unwrap()["cpu_us_per_success"]
            .is_null());
        assert!(!rows.to_string().contains("capacity_attempts"));
        module.module.version = "2.1.0".into();
        assert!(project(&module)[0].get("web_capacity").is_none());
    }

    #[test]
    fn changes_are_detected_without_returning_private_module_context() {
        let module: ModuleResult = serde_json::from_value(json!({
            "module":{"id":"storage.mixed","version":"3.0.0"},
            "status":"completed","cycle":0,
            "started_at":"2026-11-08T12:00:00Z","finished_at":"2026-11-08T12:00:01Z",
            "duration_ms":1000,"metrics":[],
            "context":{"scratch_mount":{"name":"private-path"},"plan":{"fixture_bytes":4096}}
        }))
        .unwrap();
        let mut different = module.clone();
        different.status = ModuleStatus::Degraded;
        different.context["plan"]["fixture_bytes"] = json!(8192);
        let mut other = module.clone();
        other.context["scratch_mount"]["name"] = json!("other-path");
        let mut failed = module.clone();
        failed.status = ModuleStatus::Failed;
        let mut later = module.clone();
        later
            .context
            .insert("ignored".into(), json!("unused-detail"));
        let mut updated = module.clone();
        updated.module.version = "3.0.1".into();
        let mut list = [module, different, failed, other, later, updated];
        for (i, item) in list.iter_mut().enumerate() {
            item.cycle = i as u32;
        }
        let bytes = serde_json::to_string(&Results(&list)).unwrap();
        for hidden in [
            "path",
            "context",
            "ignored",
            "unused-detail",
            "fixture_bytes",
        ] {
            assert!(!bytes.contains(hidden));
        }
        let rows: Vec<Value> = serde_json::from_str(&bytes).unwrap();
        assert_eq!(rows.len(), 5);
        for (row, (cycle, expected)) in rows.iter().zip([
            (0, "initial"),
            (1, "changed"),
            (3, "changed"),
            (4, "initial"),
            (5, "changed"),
        ]) {
            assert_eq!(row["settings"], expected);
            assert_eq!(row["cycle"], cycle);
        }
    }
}
