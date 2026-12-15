//! Reconstruct deployment metrics independently of the engine. A halted
//! attempt can carry an ordered prefix but can never contribute a score.

use super::{close_positive, contracts::withheld};
use darcbench_protocol::{
    deployment::{DeploymentTrace, HealthAttempt, HealthOutcome, LaunchPhase, Operation, Outcome},
    metrics::ModuleStatus,
    ModuleResult,
};
use serde::Deserialize;
use serde_json::Value;

const STARTS: usize = 7;
const PROBES: usize = 5;
const DEADLINE_NS: u64 = 30_000_000_000;
const POLL_NS: u64 = 2_000_000;

fn decode(raw: &Value) -> Option<DeploymentTrace> {
    for (name, bound) in [("builds", 2), ("startup", STARTS), ("health", PROBES)] {
        if raw.get(name)?.as_array()?.len() > bound {
            return None;
        }
    }
    let trace = DeploymentTrace::deserialize(raw).ok()?;
    // Require explicit nulls for unobserved fields in this contract.
    (serde_json::to_value(&trace).ok()? == *raw).then_some(trace)
}

fn valid_response(a: &HealthAttempt) -> bool {
    if a.last_status
        .is_some_and(|s| a.polls == 0 || !(200..=599).contains(&s))
        || u64::from(a.polls.saturating_sub(1)) * POLL_NS > a.elapsed_ns.min(DEADLINE_NS)
    {
        return false;
    }
    match a.outcome {
        HealthOutcome::Success => {
            a.last_status == Some(404) && (1..=DEADLINE_NS).contains(&a.elapsed_ns)
        }
        HealthOutcome::ClockUnresolved => a.last_status == Some(404) && a.elapsed_ns == 0,
        HealthOutcome::LaunchFailed | HealthOutcome::AddressUnavailable => a.polls == 0,
        HealthOutcome::Deadline => a.elapsed_ns >= DEADLINE_NS,
        HealthOutcome::Cancelled => a.last_status != Some(404),
    }
}

fn valid_clocks(t: &DeploymentTrace, duration_ms: f64, interrupted: bool) -> bool {
    let mut elapsed = 0u128;
    for op in t
        .builds
        .iter()
        .chain(&t.save)
        .chain(&t.load)
        .chain(&t.startup)
    {
        match op.outcome {
            Outcome::Success if op.elapsed_ns == 0 => return false,
            Outcome::ClockUnresolved if op.elapsed_ns != 0 => return false,
            _ => {}
        }
        elapsed += u128::from(op.elapsed_ns);
    }
    for (i, response) in t.health.iter().enumerate() {
        if !valid_response(response)
            || (response.outcome == HealthOutcome::Cancelled
                && (!interrupted || i + 1 != t.health.len()))
        {
            return false;
        }
        elapsed += u128::from(response.elapsed_ns);
    }
    // Each clock is nested in the module interval. Allow one nanosecond
    // for conversion between floating-point milliseconds and integer ticks.
    duration_ms.is_finite() && duration_ms >= 0.0 && elapsed as f64 <= duration_ms * 1e6 + 1.0
}

fn seconds(op: Option<&Operation>) -> Option<f64> {
    op.filter(|op| op.outcome == Outcome::Success)
        .map(|op| op.elapsed_ns as f64 / 1_000_000_000.0)
}

fn valid_order(t: &DeploymentTrace, interrupted: bool) -> bool {
    let before_launch = interrupted && t.launch == LaunchPhase::NotReached;
    let built = seconds(t.builds.first()).is_some();
    let saved = seconds(t.save.as_ref()).is_some();
    let archive = saved && t.archive_bytes.is_some_and(|bytes| bytes > 0);
    // Any guard may halt a prefix. A later phase proves the earlier
    // operations were reached, even if they returned an error.
    if t.builds.is_empty() && !before_launch
        || t.builds.len() == 2 && !built
        || t.builds.len() < 2 && t.save.is_some()
        || built && !before_launch && t.save.is_none()
        || !saved && t.archive_bytes.is_some()
        || archive != t.tag_removed.is_some()
        || t.load.is_some() && t.tag_removed != Some(true)
        || t.tag_removed == Some(true) && !before_launch && t.load.is_none()
    {
        return false;
    }

    match t.launch {
        LaunchPhase::NotReached => interrupted && t.startup.is_empty() && t.health.is_empty(),
        LaunchPhase::ImageUnavailable | LaunchPhase::LimitsUnavailable => {
            t.startup.is_empty() && t.health.is_empty()
        }
        LaunchPhase::Startup => interrupted && t.health.is_empty(),
        LaunchPhase::LoopbackUnavailable => t.startup.len() == STARTS && t.health.is_empty(),
        LaunchPhase::Health => {
            t.startup.len() == STARTS && (interrupted || t.health.len() == PROBES)
        }
    }
}

fn distribution(
    module: &ModuleResult,
    key: &str,
    attempts: usize,
    times: impl Iterator<Item = u64>,
) -> bool {
    let successful: Vec<_> = times.collect();
    let complete = successful.len() == attempts;
    if complete == withheld(module, key) {
        return false;
    }
    if successful.len() < attempts.div_ceil(2) {
        return module.metric(key).is_none();
    }
    module.metric(key).is_some_and(|metric| {
        metric.samples.len() == successful.len()
            && metric
                .samples
                .iter()
                .zip(successful)
                .all(|(sample, ns)| close_positive(sample.value, ns as f64 / 1_000_000.0))
    })
}

fn matches_metrics(m: &ModuleResult, t: &DeploymentTrace) -> bool {
    let first = seconds(t.builds.first());
    let repeat = seconds(t.builds.get(1));
    let rate = |op: Option<&Operation>| {
        let mib = t.archive_bytes.filter(|&b| b != 0)? as f64 / 1_048_576.0;
        Some(mib / seconds(op)?)
    };
    for (key, expected) in [
        ("build.uncached", first),
        ("build.cached", repeat),
        ("cache.speedup", first.zip(repeat).map(|(a, b)| a / b)),
        ("image.save", rate(t.save.as_ref())),
        ("image.load", rate(t.load.as_ref())),
    ] {
        match (m.metric(key), expected) {
            (Some(metric), Some(value))
                if close_positive(metric.value, value) && !withheld(m, key) => {}
            (None, None) => {} // Omission reasons checked in the metric contract.
            _ => return false,
        }
    }
    let startup = "startup.cold";
    let health = "health.to_serving";
    if matches!(
        t.launch,
        LaunchPhase::ImageUnavailable | LaunchPhase::LimitsUnavailable
    ) {
        return !m.context.contains_key("sandbox")
            && m.metric(startup).is_none()
            && withheld(m, startup)
            && m.metric(health).is_none();
    }
    m.context.contains_key("sandbox")
        && distribution(
            m,
            startup,
            STARTS,
            t.startup
                .iter()
                .filter(|op| op.outcome == Outcome::Success)
                .map(|op| op.elapsed_ns),
        )
        && distribution(
            m,
            health,
            PROBES,
            t.health
                .iter()
                .filter(|a| a.outcome == HealthOutcome::Success)
                .map(|a| a.elapsed_ns),
        )
}

pub(super) fn positions(module: &ModuleResult, key: &str) -> Option<Vec<usize>> {
    if !consistent(module) {
        return None;
    }
    let trace = decode(module.context.get("deployment_trace")?)?;
    match key {
        "startup.cold" => Some(
            trace
                .startup
                .iter()
                .enumerate()
                .filter_map(|(i, op)| (op.outcome == Outcome::Success).then_some(i))
                .collect(),
        ),
        "health.to_serving" => Some(
            trace
                .health
                .iter()
                .enumerate()
                .filter_map(|(i, a)| (a.outcome == HealthOutcome::Success).then_some(i))
                .collect(),
        ),
        _ => None,
    }
}

pub(super) fn consistent(module: &ModuleResult) -> bool {
    let interrupted = matches!(
        module.status,
        ModuleStatus::Failed | ModuleStatus::Cancelled
    );
    let raw = module.context.get("deployment_trace");
    if module.status == ModuleStatus::Skipped || (interrupted && raw.is_none()) {
        return raw.is_none() && module.metrics.is_empty();
    }
    let Some(trace) = raw.and_then(decode) else {
        return false;
    };
    valid_clocks(&trace, module.duration_ms, interrupted)
        && valid_order(&trace, interrupted)
        && if interrupted {
            module.metrics.is_empty()
        } else {
            matches_metrics(module, &trace)
        }
}

#[cfg(test)]
mod tests {
    use crate::evidence::{
        contract_tests::fixture,
        io_tests::{inspect, warn},
    };
    use darcbench_protocol::{
        metrics::{ModuleStatus, WarningCode},
        stats::summarize,
        ModuleResult,
    };
    use serde_json::{json, Value};

    fn series() -> ModuleResult {
        let mut m = fixture("deployment.container");
        m.module.version = "3.1.0".into();
        m.duration_ms = 22_120.0;
        m.context.insert("sandbox".into(), json!({
            "engine": "docker", "version": "29.1.3",
            "limits":{"memory_bytes":1073741824,"memory_controller":"v2","pids":512,"swap_bytes":0}
        }));
        let build = json!({"elapsed_ns":10_000_000_000_u64, "outcome":"success"});
        let archive = json!({"elapsed_ns":1_000_000_000, "outcome":"success"});
        let start = json!({"elapsed_ns":10_000_000, "outcome":"success"});
        let health =
            json!({"elapsed_ns":10_000_000, "outcome":"success","polls":1,"last_status":404});
        m.context.insert(
            "deployment_trace".into(),
            json!({
                "builds":[build,build], "save":archive, "archive_bytes":10_485_760,
                "tag_removed":true,"load":archive,"launch":"health",
                "startup":vec![start; 7],"health":vec![health;5]
            }),
        );
        m
    }

    fn trace(m: &mut ModuleResult) -> &mut Value {
        &mut m.context["deployment_trace"]
    }

    #[test]
    fn bind_build_durations_archive_size_and_status_to_the_metrics() {
        let m = series();
        assert!(inspect(&m).is_ok_and(|c| c.contract_checked_modules == 1));
        for (pointer, value) in [
            ("/builds/0/elapsed_ns", json!(10_000_000_001_u64)),
            ("/builds/1/outcome", json!("unsuccessful_exit")),
            ("/save/elapsed_ns", json!(1)),
            ("/archive_bytes", json!(10_485_761)),
            ("/tag_removed", json!(false)),
            ("/load/outcome", json!("clock_unresolved")),
            ("/launch", json!("loopback_unavailable")),
            ("/health/1/polls", json!(0)),
            ("/health/0/last_status", json!(502)),
            ("/health/0/elapsed_ns", json!(10_000_001)),
            ("/startup/2/outcome", json!("runtime_error")),
            ("/startup/3/elapsed_ns", json!(9_999_999)),
            ("/startup", json!([])),
        ] {
            let mut bad = m.clone();
            let Some(slot) = trace(&mut bad).pointer_mut(pointer) else {
                panic!("invalid test path {pointer}")
            };
            *slot = value;
            assert!(inspect(&bad).is_err(), "{pointer}");
        }
        let mut bad = m.clone();
        bad.duration_ms -= 0.01;
        assert!(inspect(&bad).is_err());
        let mut bad = m;
        bad.context.remove("deployment_trace");
        assert!(inspect(&bad).is_err());
    }

    fn startup_series(times_ms: [u32; 7]) -> crate::Bundle {
        let mut m = series();
        m.status = ModuleStatus::Degraded;
        let key = "startup.cold";
        warn(&mut m, Some(key), WarningCode::ValidationFailed);
        let mut samples = Vec::new();
        for (i, ms) in times_ms.into_iter().enumerate() {
            trace(&mut m)["startup"][i] = if ms == 0 {
                json!({"elapsed_ns":1_000_000,"outcome":"runtime_error"})
            } else {
                samples.push(f64::from(ms));
                json!({"elapsed_ns":ms*1_000_000,"outcome":"success"})
            };
        }
        m.duration_ms += samples.iter().sum::<f64>();
        let Some(metric) = m.metrics.iter_mut().find(|k| k.key == key) else {
            panic!("missing startup")
        };
        metric.samples.truncate(samples.len());
        for (sample, &ms) in metric.samples.iter_mut().zip(&samples) {
            sample.value = ms;
            sample.duration_ms = ms;
        }
        let Some(summary) = summarize(&samples) else {
            panic!("invalid timings")
        };
        metric.summary = summary;
        metric.value = metric.summary.median;
        crate::evidence::io_tests::quick_bundle(m)
    }

    #[test]
    fn loss_of_either_endpoint_cannot_be_reported_as_a_startup_speedup() {
        for attempts in [
            [100, 100, 100, 50, 50, 0, 0],
            [0, 0, 100, 100, 100, 50, 50],
            [100, 0, 100, 100, 50, 50, 0],
        ] {
            let b = startup_series(attempts);
            assert!(super::consistent(&b.modules[0]));
            let diagnostics = crate::performance_diagnostics(&b);
            let Some(d) = diagnostics
                .metrics
                .iter()
                .find(|d| d.key.ends_with("startup.cold"))
            else {
                panic!("missing diagnostic")
            };
            assert_eq!(d.observations, 5);
            assert_eq!(d.failed_samples, 2);
            assert_eq!(d.unlocated_failures, 0);
            assert_eq!(d.retention, None, "{attempts:?}");
            let Some(w) = d.short_windows.as_ref() else {
                panic!("missing attempt windows")
            };
            assert_eq!(w.width, 2);
            assert_eq!(
                w.opening_successes,
                attempts[..2].iter().filter(|&&ms| ms != 0).count()
            );
            assert_eq!(
                w.closing_successes,
                attempts[5..].iter().filter(|&&ms| ms != 0).count()
            );
        }
    }

    #[test]
    fn deployment_retention_respects_missing_starts_and_never_bridges_a_gap() {
        // The only change in level is adjacent to a failed operation.
        let mut b = startup_series([10, 10, 10, 0, 20, 20, 20]);
        let key = "startup.cold";
        for located in [true, false] {
            let diagnostics = crate::reliability::performance_diagnostics(&b);
            let Some(d) = diagnostics.metrics.iter().find(|d| d.key.ends_with(key)) else {
                panic!("missing diagnostic")
            };
            assert_eq!(d.failed_samples, 1);
            assert_eq!(d.unlocated_failures, usize::from(!located));
            assert_eq!(d.retention, located.then_some(0.5));
            assert!(d.spread.as_ref().is_some_and(
                |s| s.separation.is_none() && s.adjacent_ratio == located.then_some(1.0)
            ));
            trace(&mut b.modules[0])["startup"][0]["elapsed_ns"] = json!(1);
        }
    }

    #[test]
    fn interrupted_deployments_can_only_contain_an_unscored_prefix() {
        let mut m = series();
        m.status = ModuleStatus::Failed;
        m.metrics.clear();
        m.context.remove("sandbox");
        m.duration_ms = 10_000.0;
        *trace(&mut m) = json!({
            "builds":[{"elapsed_ns":10_000_000_000_u64, "outcome":"success"}],
            "save":null, "archive_bytes":null,"tag_removed":null,"load":null,
            "launch":"not_reached","startup":[],"health":[]
        });
        for status in [ModuleStatus::Failed, ModuleStatus::Cancelled] {
            m.status = status;
            assert!(inspect(&m).is_ok_and(|c| c.incomplete_modules == 1));
            let mut bad = m.clone();
            trace(&mut bad)["save"] = json!({"elapsed_ns":1, "outcome":"success"});
            assert!(inspect(&bad).is_err());
            let mut bad = m.clone();
            trace(&mut bad)["launch"] = json!("limits_unavailable");
            assert!(inspect(&bad).is_err());
            let mut bad = m.clone();
            trace(&mut bad)["builds"][0]["elapsed_ns"] = json!(u64::MAX);
            assert!(inspect(&bad).is_err());
            let mut bad = m.clone();
            bad.metrics = series().metrics;
            assert!(inspect(&bad).is_err());
        }
        m.context.clear();
        assert!(inspect(&m).is_ok()); // Rejected before runtime discovery.
    }

    #[test]
    fn keep_the_order_of_successes_and_check_the_majority_and_its_warning() {
        let mut m = series();
        m.duration_ms = 100_000.0;
        let failed = json!({"elapsed_ns":30_010_000_000_u64,"outcome":"deadline","polls":1,"last_status":503});
        trace(&mut m)["health"][1] = failed.clone();
        let key = "health.to_serving";
        let Some(health) = m.metrics.iter_mut().find(|k| k.key == key) else {
            panic!("absent health metric")
        };
        health.samples.pop();
        let Some(summary) = summarize(&[10.0; 4]) else {
            panic!("invalid test distribution")
        };
        health.summary = summary;
        assert!(inspect(&m).is_err());
        m.status = ModuleStatus::Degraded;
        warn(&mut m, Some(key), WarningCode::ValidationFailed);
        assert!(inspect(&m).is_ok());
        m.metrics.retain(|k| k.key != key);
        assert!(inspect(&m).is_err());
        trace(&mut m)["health"][2] = failed;
        assert!(inspect(&m).is_err());
        trace(&mut m)["health"][3] =
            json!({"elapsed_ns":1,"outcome":"launch_failed","polls":0,"last_status":null});
        assert!(inspect(&m).is_ok());
        trace(&mut m)["health"][3]["polls"] = json!(1);
        assert!(inspect(&m).is_err());
    }
}
