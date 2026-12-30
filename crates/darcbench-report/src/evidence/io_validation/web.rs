//! Independent checks for the closed-loop capacity and open-loop latency phases.

use super::*;
use serde::Serialize;
use std::time::Duration;

mod capacity;
pub(crate) use capacity::capacity_diagnostics;
pub use capacity::{WebCapacity, WebCapacityShape};

const SMALL: &str = "requests.small_keepalive";
const MEAN: &str = "latency.small_mean";
const TAIL: &str = "latency.small_p99";
pub(in crate::evidence) const SHAPES: [(&str, &str, f64); 5] = [
    (SMALL, "req/s", 1.0),
    ("connections.plaintext", "conn/s", 1.0),
    ("connections.tls", "conn/s", 1.0),
    ("throughput.medium", "MiB/s", 1.0 / 16.0),
    ("throughput.large", "MiB/s", 1.0),
];
const CAPACITY: Issue = (SMALL, "context.capacity_attempts");
const PROBES: Issue = (MEAN, "context.latency_probes");
const LATENCY: Issue = (MEAN, "context.latency_attempts");

#[derive(Deserialize)]
struct Capacity {
    rep: u32,
    warmup: bool,
    duration_ms: f64,
    completed: u64,
    errors: u64,
    seconds: f64,
}

#[derive(Deserialize)]
struct Schedule {
    scheduled: u64,
    completed: u64,
    errors: u64,
    saturated: bool,
    worker_starvation: u64,
    slip_mean_ms: f64,
}

#[derive(Deserialize)]
struct Probe {
    offered_rate_per_s: f64,
    #[serde(flatten)]
    schedule: Schedule,
}

#[derive(Deserialize)]
struct Latency {
    rep: u32,
    warmup: bool,
    duration_ms: f64,
    achieved_rate_per_s: f64,
    process_cpu_pct: Value,
    slip_p99_ms: f64,
    response_sum_ms: f64,
    response_p99_ms: f64,
    p99_less: u64,
    p99_equal: u64,
    #[serde(flatten)]
    schedule: Schedule,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WebLatency {
    pub offered_rate_per_s: f64,
    /// A fraction of measured small-object capacity, after probe backoff.
    pub load_share: f64,
    pub repetitions: Vec<WebWindow>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WebWindow {
    pub rep: u32,
    pub scheduled: u64,
    pub completed: u64,
    pub errors: u64,
    pub achieved_rate_per_s: f64,
    pub saturated: bool,
    pub late_pickups: u64,
    pub process_cpu_pct: Option<f64>,
    /// All scheduled requests contribute to slip, including failures.
    pub slip_p99_ms: f64,
    /// Successful responses only. None when no request succeeded.
    pub p99: Option<WebTail>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WebTail {
    pub value_ms: f64,
    /// One-based index among successful responses.
    pub rank: u64,
    pub positions_above_rank: u64,
    /// Can be lower than the number of positions above the rank due to ties.
    pub strictly_slower: u64,
}

impl Latency {
    fn diagnostic(&self) -> Option<WebWindow> {
        let s = &self.schedule;
        let n = s.completed;
        if n.checked_add(s.errors)? != s.scheduled {
            return None;
        }
        let p99 = if n > 0 {
            let rank = n - n / 100;
            let last_equal = self.p99_less.checked_add(self.p99_equal)?;
            if self.p99_less >= rank || last_equal < rank {
                return None;
            }
            Some(WebTail {
                value_ms: self.response_p99_ms,
                rank,
                positions_above_rank: n - rank,
                strictly_slower: n.checked_sub(last_equal)?,
            })
        } else {
            None
        };
        Some(WebWindow {
            rep: self.rep,
            scheduled: s.scheduled,
            completed: n,
            errors: s.errors,
            achieved_rate_per_s: self.achieved_rate_per_s,
            saturated: s.saturated,
            late_pickups: s.worker_starvation,
            process_cpu_pct: self.process_cpu_pct.as_f64(),
            slip_p99_ms: self.slip_p99_ms,
            p99,
        })
    }

    /// The clock window excludes connection warm-up but includes
    /// the drain. Its duration is independent of the reported rate.
    fn window_ms(&self, module: &ModuleResult, row: &Value) -> Option<f64> {
        let n = self.schedule.completed;
        if matches!(module.module.version.as_str(), "2.0.0" | "2.0.1") {
            self.process_cpu_pct
                .as_f64()
                .filter(|p| p.is_finite() && *p >= 0.0)?;
            return Some(if n == 0 {
                self.duration_ms
            } else {
                n as f64 / self.achieved_rate_per_s * 1000.0
            });
        }
        let window = clock_window(module, MEAN, row)?.as_secs_f64();
        if self.achieved_rate_per_s != n as f64 / window {
            return None;
        }
        Some(window * 1000.0)
    }
}

/// CPU and wall reads are separate clocks. A missing CPU delta must be
/// explicit and explained for the affected metric, even on a warm-up.
fn clock_window(module: &ModuleResult, key: &str, row: &Value) -> Option<Duration> {
    let window = Duration::from_nanos(row.get("window_ns")?.as_u64()?);
    if window.is_zero() {
        return None;
    }
    let cpu = row.get("process_cpu_ns")?;
    let pct = row.get("process_cpu_pct")?;
    if cpu.is_null() {
        if !pct.is_null()
            || !module.warnings.iter().any(|w| {
                w.code == WarningCode::Informational && w.metric_key.as_deref() == Some(key)
            })
        {
            return None;
        }
    } else {
        let used = Duration::from_nanos(cpu.as_u64()?).as_secs_f64();
        if pct.as_f64()? != used / window.as_secs_f64() * 100.0 {
            return None;
        }
    }
    Some(window)
}

pub(in crate::evidence) fn supported(module: &ModuleResult) -> bool {
    module.module.id.as_str() == "web.static"
        && matches!(
            module.module.version.as_str(),
            "2.0.0" | "2.0.1" | "2.1.0" | "2.1.1" | "2.1.2" | "2.2.0"
        )
}

/// A zero timer for a successful request is distinct from an empty window.
/// Check context even when a producer omitted the corresponding metric.
pub(crate) fn unresolved_web_latencies(
    module: &ModuleResult,
) -> impl Iterator<Item = &'static str> + '_ {
    let rows = module
        .context
        .get("latency_attempts")
        .filter(|_| supported(module))
        .and_then(Value::as_array);
    [(MEAN, "response_sum_ms"), (TAIL, "response_p99_ms")]
        .into_iter()
        .filter_map(move |(key, field)| {
            rows?
                .iter()
                .any(|row| {
                    row["warmup"] == false
                        && row["completed"].as_u64().is_some_and(|n| n > 0)
                        && row[field].as_f64() == Some(0.0)
                })
                .then_some(key)
        })
}

/// Keep every measured window, including failures and saturated schedules.
/// The caller reports evidence verification separately.
pub fn latency_diagnostics(module: &ModuleResult) -> Option<WebLatency> {
    if !supported(module) {
        return None;
    }
    let context = &module.context;
    let mut repetitions = Vec::new();
    for row in context.get("latency_attempts")?.as_array()? {
        let attempt = Latency::deserialize(row).ok()?;
        if !attempt.warmup {
            repetitions.push(attempt.diagnostic()?);
        }
    }
    if repetitions.is_empty() {
        return None;
    }
    Some(WebLatency {
        offered_rate_per_s: context.get("latency_offered_rate_per_s")?.as_f64()?,
        load_share: context.get("latency_load_share")?.as_f64()?,
        repetitions,
    })
}

impl Schedule {
    /// The open schedule rounds down to whole arrivals. Saturation
    /// depends on all scheduled arrivals, including failures.
    fn valid(&self, offered: f64, phase_ms: u64) -> bool {
        if !offered.is_finite() || offered <= 0.0 {
            return false;
        }
        let rate = offered.clamp(0.001, 10_000_000.0);
        let count = (rate * Duration::from_millis(phase_ms).as_secs_f64()).max(1.0) as u64;
        let period_ms = Duration::from_secs_f64(1.0 / rate).as_secs_f64() * 1000.0;
        let saturated = self.worker_starvation as f64 > count as f64 * 0.05
            || self.slip_mean_ms > (period_ms * 0.5).max(1.0)
            || (self.completed as f64) < count as f64 * 0.95;
        self.scheduled == count
            && count <= 1 << 20
            && self.completed.checked_add(self.errors) == Some(count)
            && self.worker_starvation <= count
            // Late dispatches counted as starvation were already
            // behind by more than a period and the scheduler floor.
            && fits(self.worker_starvation as f64 * period_ms.max(1.0),
                self.slip_mean_ms * count as f64 * (1.0 + 2.0 * count as f64 * f64::EPSILON))
            && self.slip_mean_ms.is_finite()
            && self.slip_mean_ms >= 0.0
            && self.saturated == saturated
    }
}

pub(super) fn check(plan: &Plan<'_>) -> Result<f64> {
    let m = plan.module;
    let ctx = &m.context;
    if ctx.get("tls_resumption").and_then(Value::as_bool) != Some(false) {
        return Err(("", "context.tls_resumption"));
    }
    if matches!(
        m.module.version.as_str(),
        "2.1.0" | "2.1.1" | "2.1.2" | "2.2.0"
    ) && ctx.get("process_cpu_clock").and_then(Value::as_str) != Some("CLOCK_PROCESS_CPUTIME_ID")
    {
        return Err(("", "context.process_cpu_clock"));
    }
    let connections = ctx
        .get("connections")
        .and_then(Value::as_u64)
        .filter(|n| (2..=64).contains(n))
        .ok_or(BAD_PLAN)?;
    let workers = (2 * connections).min(256) as f64;
    if ctx.get("measured_reps").and_then(Value::as_u64) != Some(plan.measured as u64)
        || ctx.get("object_sizes") != Some(&serde_json::json!([1024, 65536, 1048576]))
        || ctx.get("scope").and_then(Value::as_str) != Some("in_process_loopback")
        || ctx.get("protocol").and_then(Value::as_str) != Some("HTTP/1.1")
        || ctx.get("latency_load_share_target").and_then(Value::as_f64) != Some(0.25)
        || m.metrics.iter().any(|metric| {
            metric.key != MEAN
                && metric.key != TAIL
                && !SHAPES.iter().any(|(key, _, _)| *key == metric.key)
        })
    {
        return Err(BAD_PLAN);
    }
    let phase_ms = plan.target_ms.max(300);
    let mut elapsed = 0.0;
    let capacity = ctx
        .get("capacity_attempts")
        .and_then(Value::as_object)
        .filter(|map| map.len() == SHAPES.len())
        .ok_or(CAPACITY)?;
    let mut small = Vec::new();
    for (key, unit, factor) in SHAPES {
        let entries = capacity
            .get(key)
            .and_then(Value::as_array)
            .filter(|v| v.len() == plan.reps())
            .ok_or(CAPACITY)?;
        let mut series = Vec::new();
        let mut usable = Vec::new();
        for (i, row) in entries.iter().enumerate() {
            let entry = Capacity::deserialize(row).map_err(|_| (key, CAPACITY.1))?;
            if (entry.rep, entry.warmup) != plan.phase(i)
                || !fits(phase_ms as f64, entry.seconds * 1000.0)
                || !fits(entry.seconds * 1000.0, entry.duration_ms)
                || entry.completed.checked_add(entry.errors).is_none()
                || (m.module.version != "2.0.0"
                    && !entry.warmup
                    && entry.completed == 0
                    && entry.errors == 0
                    && !warned(m, Some(key), WarningCode::GeneratorSaturated))
                || (!entry.warmup
                    && entry.errors > 0
                    && !warned(m, Some(key), WarningCode::ValidationFailed))
            {
                return Err((key, CAPACITY.1));
            }
            elapsed += entry.duration_ms;
            let value = entry.completed as f64 / entry.seconds * factor;
            if !entry.warmup && value > 0.0 {
                usable.push(value);
            }
            series.push(MetricSample {
                rep: entry.rep,
                warmup: entry.warmup,
                duration_ms: entry.duration_ms,
                value,
            });
        }
        if m.module.version == "2.2.0" && WebCapacityShape::collect(m, key, entries).is_none() {
            return Err((key, CAPACITY.1));
        }
        plan.series(
            key,
            unit,
            Direction::HigherIsBetter,
            false,
            &series,
            usable.len() >= 3,
        )?;
        if key == SMALL {
            small = usable;
        }
    }

    let probes = ctx
        .get("latency_probes")
        .and_then(|v| Vec::<Probe>::deserialize(v).ok())
        .ok_or(PROBES)?;
    let rows = ctx
        .get("latency_attempts")
        .and_then(Value::as_array)
        .ok_or(LATENCY)?;
    let share = ctx
        .get("latency_load_share")
        .and_then(Value::as_f64)
        .ok_or(PROBES)?;
    let offered = ctx
        .get("latency_offered_rate_per_s")
        .and_then(Value::as_f64)
        .ok_or(PROBES)?;
    let Some(capacity) = summarize(&small)
        .filter(|_| small.len() >= 3)
        .map(|s| s.median)
    else {
        if !probes.is_empty()
            || !rows.is_empty()
            || share != 0.0
            || offered != 0.0
            || m.metric(MEAN).is_some()
            || m.metric(TAIL).is_some()
            || !warned(m, None, WarningCode::ValidationFailed)
        {
            return Err(PROBES);
        }
        return Ok(elapsed);
    };
    if !(1..=5).contains(&probes.len()) || rows.len() != plan.reps() {
        return Err(PROBES);
    }
    let mut expected = capacity * 0.25;
    for (i, probe) in probes.iter().enumerate() {
        let last = i + 1 == probes.len();
        if !close_positive(probe.offered_rate_per_s, expected)
            || !probe.schedule.valid(expected, phase_ms)
            || (!last && !probe.schedule.saturated)
            || (last && probe.schedule.saturated && probes.len() < 5)
        {
            return Err(PROBES);
        }
        elapsed += phase_ms as f64;
        if !last {
            expected /= 2.0;
        }
    }
    if !close_positive(offered, expected) || !close_positive(share, expected / capacity) {
        return Err(PROBES);
    }
    let mut means = Vec::new();
    let mut tails = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let attempt = Latency::deserialize(row).map_err(|_| LATENCY)?;
        let (rep, warmup) = plan.phase(i);
        let s = &attempt.schedule;
        let n = s.completed;
        let duration_ms = attempt.duration_ms;
        if (attempt.rep, attempt.warmup) != (rep, warmup)
            || !s.valid(expected, phase_ms)
            || !fits(phase_ms as f64, duration_ms)
            || !attempt.achieved_rate_per_s.is_finite()
            || attempt.achieved_rate_per_s < 0.0
            || (n == 0) != (attempt.achieved_rate_per_s == 0.0)
        {
            return Err(LATENCY);
        }
        elapsed += duration_ms;
        let window = attempt.window_ms(m, row).ok_or(LATENCY)?;
        // Slip is recorded for every request, including errors.
        // Each successful response includes at least its own slip.
        let rank = (99 * s.scheduled).div_ceil(100);
        let slip_sum = s.slip_mean_ms * s.scheduled as f64;
        let slack = 1.0 + 2.0 * s.scheduled as f64 * f64::EPSILON;
        let p99 = attempt.slip_p99_ms;
        if !fits((s.scheduled - rank + 1) as f64 * p99, slip_sum * slack)
            || !fits(
                slip_sum,
                (rank as f64 * p99 + (s.scheduled - rank) as f64 * window) * slack,
            )
            || !fits(
                slip_sum,
                (attempt.response_sum_ms + s.errors as f64 * window) * slack,
            )
            // Service intervals on a single worker cannot overlap.
            // Using slip from failed requests too is conservative.
            || !fits(attempt.response_sum_ms, (workers * window + slip_sum) * slack)
            || (s.errors == 0 && !fits(p99, attempt.response_p99_ms))
        {
            return Err(LATENCY);
        }
        if !fits(phase_ms as f64, window)
            || !fits(window, duration_ms)
            || !fits(attempt.slip_p99_ms, window)
            || !fits(s.slip_mean_ms, window)
            || !plausible_tail(
                n,
                attempt.response_p99_ms,
                attempt.p99_less,
                attempt.p99_equal,
                attempt.response_sum_ms,
                window,
            )
            || (!warmup && s.errors > 0 && !warned(m, Some(MEAN), WarningCode::ValidationFailed))
            || (!warmup && n < 100 && !warned(m, Some(TAIL), WarningCode::ValidationFailed))
            || (!warmup && s.saturated && !warned(m, Some(MEAN), WarningCode::GeneratorSaturated))
        {
            return Err(LATENCY);
        }
        means.push(MetricSample {
            rep,
            warmup,
            duration_ms,
            value: attempt.response_sum_ms / n.max(1) as f64,
        });
        tails.push(MetricSample {
            rep,
            warmup,
            duration_ms,
            value: attempt.response_p99_ms,
        });
    }
    for (key, series) in [(MEAN, means), (TAIL, tails)] {
        let usable = series.iter().filter(|s| !s.warmup && s.value > 0.0).count();
        let unresolved = matches!(m.module.version.as_str(), "2.1.1" | "2.1.2" | "2.2.0")
            && unresolved_web_latencies(m).any(|affected| affected == key);
        plan.series(
            key,
            "ms",
            Direction::LowerIsBetter,
            key == TAIL,
            &series,
            usable >= 3 && !unresolved,
        )?;
    }
    Ok(elapsed)
}
