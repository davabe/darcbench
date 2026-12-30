//! Independent reconstruction of pgbench 17 scheduled phases.
//! The image's text parser belongs to the producer. Here the inputs are
//! the signed phase summaries and per-client transaction records.

use super::{
    close_positive,
    contracts::{withheld, Observation::*, Rule},
};
use darcbench_protocol::{
    metrics::WarningCode,
    Direction::{HigherIsBetter as Higher, LowerIsBetter as Lower},
    ModuleResult,
};
use serde::Deserialize;
use serde_json::Value;

mod timing;
pub use timing::{pgbench_timing_diagnostics, PgbenchP95, PgbenchTiming};

const LAG_TOLERANCE_MS: f64 = 5.0;
const SCHEDULED_CLIENTS: u64 = 4;

pub(super) fn comparability(version: &str) -> Option<&'static [&'static str]> {
    const KEYS: &[&str] = &[
        "postgres_image",
        "postgres_version",
        "pgbench_version",
        "scale_factor",
        "fsync",
        "synchronous_commit",
        "wal_level",
        "data_directory_is_tmpfs",
        "latency_sampling",
        "sandbox",
    ];
    match version {
        "1.0.1" | "1.0.2" => Some(&KEYS[..8]),
        "2.0.0" => Some(&KEYS[..9]),
        "2.1.0" => Some(KEYS),
        _ => None,
    }
}

pub(super) fn rules(version: &str) -> Option<&'static [Rule]> {
    const ALL: &[Rule] = &[
        ("read.tps", "tx/s", Higher, Single),
        ("write.tps", "tx/s", Higher, Single),
        ("read.latency_mean", "ms", Lower, Single),
        (
            "read.latency_estimated_p95",
            "ms",
            Lower,
            Estimated("read.latency_mean"),
        ),
        ("write.latency_mean", "ms", Lower, Single),
        (
            "write.latency_estimated_p95",
            "ms",
            Lower,
            Estimated("write.latency_mean"),
        ),
        ("read.latency_p50", "ms", Lower, Observed(50)),
        ("read.latency_p95", "ms", Lower, Observed(95)),
        ("read.latency_p99", "ms", Lower, Observed(99)),
        ("write.latency_p50", "ms", Lower, Observed(50)),
        ("write.latency_p95", "ms", Lower, Observed(95)),
        ("write.latency_p99", "ms", Lower, Observed(99)),
    ];
    match version {
        "1.0.1" | "1.0.2" => Some(&ALL[..6]),
        "2.0.0" | "2.1.0" => Some(ALL),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    select_only: Option<bool>,
    scale: Option<u64>,
    simple_protocol: bool,
    clients: Option<u64>,
    threads: Option<u64>,
    max_tries: Option<u64>,
    duration_s: Option<u64>,
    truncated: bool,
    scheduled: bool,
    max_lag_ms: Option<f64>,
    tps: f64,
    latency_mean_ms: f64,
    latency_stddev_ms: Option<f64>,
    schedule_lag_ms: Option<f64>,
    transactions: u64,
    failed: Option<u64>,
    aborted_clients: u64,
}

impl Summary {
    fn matches(&self, read: bool, scheduled: bool) -> bool {
        let clients = if scheduled { SCHEDULED_CLIENTS } else { 8 };
        self.select_only == Some(read)
            && self.scale == Some(10)
            && self.simple_protocol
            && self.clients == Some(clients)
            && self.threads == Some(clients)
            && self.max_tries == Some(1)
            && self.duration_s == Some(20)
            && !self.truncated
            && self.scheduled == scheduled
            && self.tps > 0.0
            && self.transactions > 0
            && self.failed == Some(0)
            && self.aborted_clients == 0
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Phase {
    offered_tps: u64,
    summary: Summary,
    trace: Trace,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trace {
    complete: bool,
    rows: Vec<[u64; 4]>,
}

impl Phase {
    fn read(value: &Value) -> Option<Self> {
        if value.get("trace")?.get("rows")?.as_array()?.len() > 8192 {
            return None;
        }
        Self::deserialize(value)
            .ok()
            .filter(|p| p.offered_tps == 200)
    }

    fn reconstruct(&self, read: bool) -> Option<Vec<u64>> {
        let summary = &self.summary;
        let rows = &self.trace.rows;
        if !summary.matches(read, true)
            || !self.trace.complete
            || summary.transactions != rows.len() as u64
            || summary.latency_mean_ms <= 0.0
        {
            return None;
        }
        let mut next = [1_u64; SCHEDULED_CLIENTS as usize];
        let mut values = Vec::with_capacity(rows.len());
        let mut lag_total = 0;
        let mut worst_lag = 0;
        for &[client, sequence, us, lag] in rows {
            let expected = next.get_mut(usize::try_from(client).ok()?)?;
            if sequence != *expected || us == 0 || us > 300_000_000 || lag > us {
                return None;
            }
            *expected += 1;
            values.push(us);
            lag_total += lag;
            worst_lag = worst_lag.max(lag);
        }
        if next.contains(&1) {
            return None;
        }

        // Use a second pass around the mean, independent of the producer's
        // integer moment formula. pgbench rounds each summary to 0.001 ms.
        let n = rows.len() as f64;
        let mean = values.iter().sum::<u64>() as f64 / n;
        let squares: f64 = values.iter().map(|&us| (us as f64 - mean).powi(2)).sum();
        let agrees = |us: f64, ms: f64| ms >= 0.0 && (us - ms * 1000.0).abs() <= 0.501;
        if !agrees(mean, summary.latency_mean_ms)
            || !agrees((squares / n).sqrt(), summary.latency_stddev_ms?)
            || !agrees(lag_total as f64 / n, summary.schedule_lag_ms?)
            || !agrees(worst_lag as f64, summary.max_lag_ms?)
        {
            return None;
        }
        values.sort_unstable();
        Some(values)
    }
}

type Issue = (&'static str, &'static str);

/// Historical failures and early stops have no diagnostics. A later failure
/// can carry up to four summaries, with gaps where a phase was rejected.
/// The trace is deliberately absent. Keep the attempt incomplete and
/// ineligible for any metric, including reconstructed latency percentiles.
pub(super) fn partial_consistent(module: &ModuleResult) -> bool {
    use darcbench_protocol::metrics::ModuleStatus;

    let Some(raw) = module.context.get("pgbench_partial") else {
        return true;
    };
    let Some(phases) = raw.as_object() else {
        return false;
    };
    if !matches!(
        module.status,
        ModuleStatus::Failed | ModuleStatus::Cancelled
    ) || !module.metrics.is_empty()
        || module.context.len() != 1
        || !(1..=4).contains(&phases.len())
    {
        return false;
    }
    phases.iter().all(|(key, value)| {
        let (read, scheduled) = match key.as_str() {
            "read.tps" => (true, false),
            "write.tps" => (false, false),
            "read.latency_mean" => (true, true),
            "write.latency_mean" => (false, true),
            _ => return false,
        };
        let Ok(s) = Summary::deserialize(value) else {
            return false;
        };
        s.matches(read, scheduled)
            && s.latency_mean_ms >= 0.0
            && s.latency_stddev_ms.is_none_or(|n| n >= 0.0)
            && if scheduled {
                (4..=8192).contains(&s.transactions)
                    && s.latency_mean_ms > 0.0
                    && s.latency_stddev_ms.is_some()
                    && matches!((s.schedule_lag_ms, s.max_lag_ms), (Some(avg), Some(max))
                        if avg >= 0.0 && avg <= max && avg <= s.latency_mean_ms && max <= 300_000.0)
            } else {
                s.schedule_lag_ms.is_none() && s.max_lag_ms.is_none()
            }
    })
}

pub(super) fn check(module: &ModuleResult) -> Result<(), Issue> {
    check_with(module, |_, _, _| {})
}

fn check_with(
    module: &ModuleResult,
    mut verified: impl FnMut(&'static str, &Phase, &[u64]),
) -> Result<(), Issue> {
    for (key, expected) in [
        ("workload_version", module.module.version.as_str()),
        ("scale_factor", "10"),
        ("latency_sampling", "pgbench17_scheduled_us_nearest_rank_v1"),
    ] {
        if module.context.get(key).and_then(Value::as_str) != Some(expected) {
            return Err(("read.tps", "context.pgbench"));
        }
    }

    let matches = |key: &str, value| {
        module
            .metric(key)
            .is_some_and(|m| close_positive(m.value, value))
    };
    let omitted = |key: &str| module.metric(key).is_none() && withheld(module, key);
    for (prefix, tps, mean) in [
        ("read", "read.tps", "read.latency_mean"),
        ("write", "write.tps", "write.latency_mean"),
    ] {
        let read = prefix == "read";
        let summary = module
            .context
            .get(&format!("{tps}.phase"))
            .and_then(|v| Summary::deserialize(v).ok())
            .ok_or((tps, "context.throughput_phase"))?;
        let ok = if summary.matches(read, false) {
            matches(tps, summary.tps)
                && summary.schedule_lag_ms.is_none()
                && summary.max_lag_ms.is_none()
        } else {
            omitted(tps)
        };
        if !ok {
            return Err((tps, "context.throughput_phase"));
        }

        let issue = (mean, "context.latency_phase");
        let phase = module
            .context
            .get(&format!("{mean}.phase"))
            .and_then(Phase::read)
            .ok_or(issue)?;
        let estimate = format!("{prefix}.latency_estimated_p95");
        let observed = [50, 95, 99].map(|p| format!("{prefix}.latency_p{p}"));
        let saturated = module.warnings.iter().any(|w| {
            w.code == WarningCode::GeneratorSaturated && w.metric_key.as_deref() == Some(mean)
        });
        let Some(sorted) = phase.reconstruct(read) else {
            // A failed phase withholds every dependent metric together.
            if !omitted(mean)
                || saturated
                || module.metric(&estimate).is_some()
                || observed.iter().any(|k| module.metric(k).is_some())
            {
                return Err(issue);
            }
            continue;
        };
        let summary = &phase.summary;
        if !matches(mean, summary.latency_mean_ms)
            || !matches(
                &estimate,
                summary.latency_mean_ms + 1.645 * summary.latency_stddev_ms.ok_or(issue)?,
            )
            || saturated != (summary.schedule_lag_ms.ok_or(issue)? > LAG_TOLERANCE_MS)
        {
            return Err(issue);
        }

        // ceil(n * p / 100) - 1 is also n - 1 - floor(n * (100 - p) / 100).
        // Count back from the slowest observation, keeping ties.
        for (key, tail) in observed.iter().zip([50, 5, 1]) {
            let above = sorted.len() * tail / 100;
            if above == 0 {
                if !omitted(key) {
                    return Err(issue);
                }
            } else if !matches(key, sorted[sorted.len() - 1 - above] as f64 / 1000.0) {
                return Err(issue);
            }
        }
        verified(prefix, &phase, &sorted);
    }
    Ok(())
}
