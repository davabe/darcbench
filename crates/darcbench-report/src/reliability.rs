//! Descriptive diagnostics derived on demand, outside the signed result.
//! None of the thresholds below determine repetitions, eligibility or scores.

use std::collections::{BTreeMap, BTreeSet};

use darcbench_protocol::{
    metrics::{ModuleStatus, WarningCode},
    stats::{separated_band_cutoff, MIN_SPREAD_SAMPLES as MIN_SERIES, WIDE_RATIO},
    Direction, ModuleResult, Profile,
};
use darcbench_scoring::{sustained, CategoryKey, ScoringModel};
use serde::{Deserialize, Serialize};

use crate::Bundle;

mod dips;
pub use dips::{CycleDips, CycleRange, DipSeries, MIN_CYCLES_FOR_DIPS};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PerformanceDiagnostics {
    pub conditions: crate::RunConditions,
    /// Retained observations are separate from every collection of metrics.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub interrupted_attempts: Vec<crate::InterruptedAttempt>,
    /// Published series CVs, separate from retention and the variation of
    /// medians over time. The source scoring model determines membership.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variation: Option<darcbench_scoring::Variation>,
    pub across_cycles: bool,
    /// Per-kernel parallel speedup at the observed logical worker count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_scaling: Option<crate::CpuScaling>,
    /// All observed cycle indices, including partial cycles.
    pub observed_cycles: usize,
    /// Modules whose verified comparison facts changed between cycles.
    pub changed_modules: Vec<String>,
    /// Modules with missing comparison facts in at least one measured cycle.
    pub incomplete_modules: Vec<String>,
    /// Complete cycles in the scoring model's retention comparison, if available.
    pub retention_cycles: Option<usize>,
    /// Uncapped geometric mean over the scorer's observed metric set.
    pub aggregate_retention: Option<f64>,
    /// Post-opening observations, independent of closing-window retention.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_dips: Option<CycleDips>,
    /// Plan coverage and observations by cycle, including failed attempts.
    pub cycles: Vec<CycleDiagnostics>,
    pub missing_modules: Vec<String>,
    pub categories: Vec<CategoryDiagnostics>,
    pub metrics: Vec<MetricDiagnostics>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CycleDiagnostics {
    pub cycle: u32,
    /// Completeness uses the model's observed basket, which can be smaller
    /// than the requested plan when one module never produced a result.
    pub complete_for_retention: bool,
    /// Requested modules with no completed or degraded result this cycle.
    pub missing_modules: Vec<String>,
    pub cancelled_modules: Vec<String>,
    pub failed_modules: Vec<String>,
    /// Actual ExternalLoad warnings, including on failed or cancelled attempts.
    pub external_load_modules: Vec<String>,
    /// The nearest-rank sample sizes, including shapes below the reporting floor.
    pub storage_tails: Vec<StorageTail>,
    /// Full search decisions from storage 4.0. Missing clocks stay missing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub storage_calibration: Vec<StorageCalibration>,
    /// Both estimates when the storage screen and report use different widths.
    pub storage_write_windows: Vec<StorageWriteWindows>,
    /// Sizes apply to one stream. A copy uses two and a triad uses three.
    pub memory_plan: Option<MemoryPlan>,
    /// Whole-process CPU and successful payload volume by capacity shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_capacity: Option<crate::WebCapacity>,
    /// Open-loop load and order statistics, only when recorded.
    pub web_latency: Option<crate::WebLatency>,
    /// Per-transaction decomposition of validated pgbench 17 latency phases.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pgbench_timing: Vec<crate::PgbenchTiming>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MemoryPlan {
    pub threads: u64,
    pub single_bytes: u64,
    pub multi_bytes_per_thread: u64,
    pub multi_bytes_aggregate: u64,
    pub cache_bytes: u64,
    pub domain_check_supported: bool,
    pub cache_review: Option<CacheReview>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheReview {
    pub last_level_domains: u64,
    pub largest_llc_bytes: u64,
    pub concurrent_llc_bytes: u64,
    pub largest_l2_bytes: u64,
    pub shared_l2_bytes_per_worker: u64,
    pub single_small: bool,
    pub multi_small: bool,
    pub cache_may_spill: bool,
}

impl MemoryPlan {
    /// A single plan for a checked recording. Keep per-cycle diagnostics
    /// when the memory contract, sizing inputs or domain coverage changed.
    /// Interrupted attempts supply no measurements and do not vote.
    pub fn common(modules: &[ModuleResult]) -> Option<Self> {
        let mut memory = modules.iter().filter(|m| {
            m.module.id.as_str() == "memory.bandwidth"
                && matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
        });
        let first = memory.next()?;
        let plan = Self::recorded(first)?;
        let keys = [
            "threads",
            "plan",
            "calibration_policy",
            "isa_dispatch",
            "cache_domains",
            "cache_review",
        ];
        if !plan.domain_check_supported
            || memory.any(|m| {
                m.module.version != first.module.version
                    || keys
                        .iter()
                        .any(|&k| m.context.get(k) != first.context.get(k))
            })
        {
            return None;
        }
        Some(plan)
    }

    fn recorded(module: &ModuleResult) -> Option<Self> {
        let context = &module.context;
        let p = context.get("plan")?;
        let domain_check_supported = crate::evidence::KernelContract::of(&module.module)
            .is_some_and(crate::evidence::KernelContract::domains);
        // Never fill gaps in an older result with the reader's local caches.
        let cache_review = context
            .get("cache_review")
            .filter(|_| domain_check_supported)
            .and_then(|v| CacheReview::deserialize(v).ok());
        Some(Self {
            threads: context.get("threads")?.as_u64()?,
            single_bytes: p.get("single_bytes")?.as_u64()?,
            multi_bytes_per_thread: p.get("multi_bytes_per_thread")?.as_u64()?,
            multi_bytes_aggregate: p.get("multi_bytes_aggregate")?.as_u64()?,
            cache_bytes: p.get("cache_bytes")?.as_u64()?,
            domain_check_supported,
            cache_review,
        })
    }
}

/// Sensitivity of the same ordered storage samples to the number of
/// observations taken from each end. All ratios are direction-adjusted.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StorageWriteWindows {
    pub key: String,
    pub repetitions: usize,
    pub workload_width: usize,
    pub workload_ratio: f64,
    pub diagnostic_width: usize,
    pub diagnostic_ratio: f64,
    pub opposite_directions: bool,
    /// Whether the two estimates disagree on being strictly below 70%.
    pub threshold_disagreement: bool,
}

/// The replayed sizing decision for one primary storage shape.
/// Setup time includes the ramp and every probe, excluding the initial sync.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StorageCalibration {
    pub key: &'static str,
    pub target_ms: u64,
    pub probe_count: usize,
    pub final_probe_operations: u64,
    pub final_probe_elapsed_ns: [u64; 3],
    pub projected_operations: u64,
    pub operations_per_repetition: u64,
    pub selection: &'static str,
    pub budget_limited: bool,
    pub setup_ns: u64,
}

/// Ranks refer to positions in the sorted sample. Ties can make the number
/// of strictly slower operations smaller than the number of positions above.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StorageTail {
    pub key: &'static str,
    pub synchronous_jobs: u64,
    pub operations_per_repetition: u64,
    pub p99_rank: u64,
    pub positions_above_rank: u64,
    pub published: bool,
    /// Medians across measured repetitions. Never pool the operations.
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub p999_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CategoryDiagnostics {
    pub category: CategoryKey,
    /// Observed metrics plus anchored QD1 series withheld in every cycle.
    pub metric_count: usize,
    pub compared_metrics: usize,
    /// Unweighted median over observed, comparable metrics in this category.
    pub median_retention: Option<f64>,
    pub worst_retention: Option<f64>,
    pub worst_metric: Option<String>,
    pub screened_metrics: usize,
    pub spread_signals: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MetricDiagnostics {
    pub key: String,
    /// Only a metric anchored by the source model enters a category summary.
    pub category: Option<CategoryKey>,
    /// False for inconsistent comparison facts, version, unit, direction or repeated cycles.
    pub consistent_series: bool,
    /// Measured repetitions on short runs, cycle medians on cycling runs.
    pub observations: usize,
    pub usable_samples: usize,
    /// Excluded measured attempts, including conditional Web latencies.
    pub failed_samples: usize,
    /// Failures in a success-only series without verifiable positions.
    pub unlocated_failures: usize,
    /// Coverage of the fixed attempt positions used in a short-run comparison.
    pub short_windows: Option<WindowCoverage>,
    /// Coverage by metric, even when all expected modules finished.
    pub cycle_windows: Option<WindowCoverage>,
    pub summary_only_series: usize,
    pub degraded_cycles: usize,
    /// Closing performance divided by opening performance, adjusted for direction.
    pub retention: Option<f64>,
    /// A separate comparison of two complete cycles, outside the score.
    pub complete_endpoints: Option<EndpointComparison>,
    /// Earliest measured partial cycle to the first complete cycle.
    pub before_first_complete: Option<EndpointComparison>,
    /// Leave one metric out of the same complete-cycle retention calculation.
    /// The original measurements, retention windows and score are unchanged.
    pub aggregate_without_metric: Option<f64>,
    /// Latest later observation and its direction-adjusted performance
    /// relative to the scored cycle, when both have this metric.
    pub after_scored_cycle: Option<(u32, f64)>,
    pub spread: Option<SeriesSpread>,
    /// Individual repetitions stay grouped by cycle.
    pub within_cycles_checked: usize,
    pub within_cycle_signals: usize,
    pub within_cycle_retention: Option<WithinCycleRetention>,
}

/// Each cycle contributes at most one short-run ratio. This describes
/// the direction of change within the workload, independently of spread.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WithinCycleRetention {
    pub compared_cycles: usize,
    pub below_floor: usize,
    pub median: f64,
    pub minimum: f64,
    pub maximum: f64,
}

impl WithinCycleRetention {
    fn summarize(ratios: Vec<f64>) -> Option<Self> {
        Some(Self {
            compared_cycles: ratios.len(),
            below_floor: ratios
                .iter()
                .filter(|&&r| r < sustained::RETENTION_FLOOR)
                .count(),
            minimum: ratios.iter().copied().reduce(f64::min)?,
            maximum: ratios.iter().copied().reduce(f64::max)?,
            median: median(ratios)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EndpointComparison {
    pub opening_cycle: u32,
    pub closing_cycle: u32,
    pub opening_value: f64,
    pub closing_value: f64,
    pub ratio: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WindowCoverage {
    pub width: usize,
    pub opening_successes: usize,
    pub closing_successes: usize,
}

impl WindowCoverage {
    pub(crate) fn complete(&self) -> bool {
        self.opening_successes == self.width && self.closing_successes == self.width
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SeriesSpread {
    /// Maximum divided by minimum, including extremes.
    pub full_ratio: f64,
    /// Ratio after dropping floor(n / 4) observations from either end by rank.
    pub middle_ratio: Option<f64>,
    /// Median of larger / smaller across consecutive observations, skipping gaps.
    pub adjacent_ratio: Option<f64>,
    pub separation: Option<Separation>,
}

impl SeriesSpread {
    pub fn needs_review(&self) -> bool {
        self.middle_ratio.is_some_and(|r| r >= WIDE_RATIO) || self.separation.is_some()
    }
}

/// Two visibly separated bands can reflect a single change or repeated shifts.
/// The screen does not estimate the number of modes in a population.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Separation {
    SingleTransition,
    RepeatedSwitches,
}

type Point = (usize, f64);

fn median(mut values: Vec<f64>) -> Option<f64> {
    median_in_place(&mut values)
}

fn median_in_place(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    let high = *values.get(mid)?;
    Some(if values.len().is_multiple_of(2) {
        let low = values[mid - 1];
        low + (high - low) / 2.0
    } else {
        high
    })
}

fn ratio(a: f64, b: f64) -> Option<f64> {
    let r = a / b;
    (r.is_finite() && r > 0.0).then_some(r)
}

// Within-cycle screens never use the median adjacent ratio. Sort once
// for the rank statistics and locate transitions in the original sequence.
fn ranked_spread(
    points: &[Point],
    sorted: &mut Vec<f64>,
    unknown_positions: bool,
) -> Option<SeriesSpread> {
    let n = points.len();
    if n < 2 {
        return None;
    }
    sorted.clear();
    sorted.extend(points.iter().map(|p| p.1));
    sorted.sort_by(f64::total_cmp);
    let trim = n / 4;
    let separation = separated_band_cutoff(sorted)
        .filter(|_| {
            !unknown_positions
                && points
                    .windows(2)
                    .all(|w| w[0].0.checked_add(1) == Some(w[1].0))
        })
        .map(|high| {
            let switches = points
                .windows(2)
                .filter(|w| (w[0].1 >= high) != (w[1].1 >= high))
                .count();
            match switches {
                1 => Separation::SingleTransition,
                _ => Separation::RepeatedSwitches,
            }
        });
    Some(SeriesSpread {
        full_ratio: ratio(sorted[n - 1], sorted[0])?,
        middle_ratio: if n >= MIN_SERIES {
            ratio(sorted[n - 1 - trim], sorted[trim])
        } else {
            None
        },
        adjacent_ratio: None,
        separation,
    })
}

fn located_spread(points: &[Point], unknown_positions: bool) -> Option<SeriesSpread> {
    let mut scratch = Vec::new();
    let mut result = ranked_spread(points, &mut scratch, unknown_positions)?;
    if !unknown_positions {
        scratch.clear();
        scratch.extend(points.windows(2).filter_map(|w| {
            let [(i, a), (j, b)] = [w[0], w[1]];
            (i.checked_add(1) == Some(j))
                .then(|| ratio(a.max(b), a.min(b)))
                .flatten()
        }));
        result.adjacent_ratio = median_in_place(&mut scratch);
    }
    Some(result)
}

fn performance_ratio(opening: f64, closing: f64, direction: Direction) -> Option<f64> {
    match direction {
        Direction::HigherIsBetter => ratio(closing, opening),
        Direction::LowerIsBetter => ratio(opening, closing),
    }
}

/// Use the actual endpoint cycles. Never substitute a nearer observation
/// when the metric was absent in one of those cycles.
fn compare_endpoints(
    complete: &[u32],
    points: &[Point],
    direction: Direction,
) -> Option<EndpointComparison> {
    let [opening_cycle, .., closing_cycle] = *complete else {
        return None;
    };
    let value = |cycle| points.iter().find(|p| p.0 == cycle as usize).map(|p| p.1);
    let opening_value = value(opening_cycle)?;
    let closing_value = value(closing_cycle)?;
    Some(EndpointComparison {
        opening_cycle,
        closing_cycle,
        opening_value,
        closing_value,
        ratio: performance_ratio(opening_value, closing_value, direction)?,
    })
}

/// A completed storage attempt can legitimately withhold p99. Keep the
/// scorer's window boundaries and count the actual metric in each window.
fn cycle_windows(complete: &[u32], points: &[Point]) -> Option<WindowCoverage> {
    if complete.len() < sustained::MIN_CYCLES_FOR_RETENTION {
        return None;
    }
    let width = sustained::retention_window_width(complete.len());
    // Both lists are ordered. Count a cycle once even if a malformed
    // input repeats its metric. A missing middle differs from no overlap.
    let mut observations = points.iter().peekable();
    let mut opening_successes = 0;
    let mut closing_successes = 0;
    let mut overlap = false;
    for (index, &cycle) in complete.iter().enumerate() {
        let cycle = cycle as usize;
        while observations.next_if(|p| p.0 < cycle).is_some() {}
        if observations.peek().is_some_and(|p| p.0 == cycle) {
            overlap = true;
            opening_successes += usize::from(index < width);
            closing_successes += usize::from(index >= complete.len() - width);
        }
    }
    if !overlap {
        // A metric seen only outside complete cycles never entered this basket.
        return None;
    }
    Some(WindowCoverage {
        width,
        opening_successes,
        closing_successes,
    })
}

/// Locate windows before excluding failures. Filtering successes first can
/// move both windows into the middle when a service stops responding.
fn short_windows(points: &[Point], failures: usize) -> Option<WindowCoverage> {
    let n = points.len() + failures;
    if n < MIN_SERIES
        || points.last().is_some_and(|p| p.0 >= n)
        || points.windows(2).any(|pair| pair[0].0 >= pair[1].0)
    {
        return None;
    }
    let width = (n / 3).max(2);
    Some(WindowCoverage {
        width,
        opening_successes: points.iter().take_while(|p| p.0 < width).count(),
        closing_successes: points.iter().rev().take_while(|p| p.0 >= n - width).count(),
    })
}

fn short_retention(
    points: &[Point],
    windows: &WindowCoverage,
    direction: Direction,
    scratch: &mut Vec<f64>,
) -> Option<f64> {
    let width = windows.width;
    if points.len() < MIN_SERIES || !windows.complete() {
        return None;
    }
    scratch.clear();
    scratch.extend(points.iter().take(width).map(|p| p.1));
    let opening = median_in_place(scratch)?;
    scratch.clear();
    scratch.extend(points.iter().rev().take(width).map(|p| p.1));
    let closing = median_in_place(scratch)?;
    performance_ratio(opening, closing, direction)
}

fn storage_write_windows(module: &ModuleResult) -> impl Iterator<Item = StorageWriteWindows> + '_ {
    // Only versions with independently replayed write retention may supply
    // the signed screening ratio. Wider windows are an unscored sensitivity
    // check. Keep the same direction and original measurement order.
    let ratios = match (module.module.id.as_str(), module.module.version.as_str()) {
        ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0") => {
            module.context.get("short_run_retention_ratio")
        }
        _ => None,
    };
    module.metrics.iter().filter_map(move |metric| {
        let workload_ratio = ratios?.get(&metric.key)?.as_f64()?;
        if metric.summary.n != 5 {
            return None;
        }
        let values: Vec<Point> = metric
            .samples
            .iter()
            .filter(|s| !s.warmup)
            .map(|s| s.value)
            .enumerate()
            .collect();
        let workload_width = values.len() / 3;
        let diagnostic = short_windows(&values, 0)?;
        if workload_width == diagnostic.width
            || !workload_ratio.is_finite()
            || workload_ratio <= 0.0
            || values
                .iter()
                .any(|(_, value)| !value.is_finite() || *value <= 0.0)
        {
            return None;
        }
        let diagnostic_ratio =
            short_retention(&values, &diagnostic, metric.direction, &mut Vec::new())?;
        Some(StorageWriteWindows {
            key: metric.key.clone(),
            repetitions: values.len(),
            workload_width,
            workload_ratio,
            diagnostic_width: diagnostic.width,
            diagnostic_ratio,
            opposite_directions: (workload_ratio < 1.0 && diagnostic_ratio > 1.0)
                || (workload_ratio > 1.0 && diagnostic_ratio < 1.0),
            threshold_disagreement: (workload_ratio < 0.70) != (diagnostic_ratio < 0.70),
        })
    })
}

fn storage_tails(module: &ModuleResult) -> impl Iterator<Item = StorageTail> + '_ {
    crate::evidence::storage_tail_rows(module).filter_map(move |(key, counts)| {
        let synchronous_jobs = counts.get("synchronous_jobs")?.as_u64()?;
        let operations_per_repetition = counts.get("operations_per_repetition")?.as_u64()?;
        let p99_rank = counts.get("p99_rank")?.as_u64()?;
        // ceil(0.99 n) = n - floor(n / 100), without overflow on untrusted input.
        let positions_above_rank = operations_per_repetition / 100;
        if operations_per_repetition == 0
            || synchronous_jobs != 1
            || p99_rank != operations_per_repetition - positions_above_rank
        {
            return None;
        }
        let published = module
            .metric(key)
            .filter(|_| operations_per_repetition >= 100);
        let p99_ms = published
            .filter(|_| !crate::evidence::unresolved_storage_tails(module).any(|k| k == key))
            .map(|metric| metric.value);
        let diagnostic = |level: u64, minimum| {
            if !matches!(
                module.module.version.as_str(),
                "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0"
            ) || operations_per_repetition < minimum
            {
                return None;
            }
            let rows = counts.get("tail_observations")?.as_array()?;
            let values = rows
                .iter()
                .map(|row| {
                    row.get("quantiles")?
                        .as_array()?
                        .iter()
                        .find(|q| q.get("permille").and_then(|v| v.as_u64()) == Some(level))?
                        .get("value_ms")?
                        .as_f64()
                        .filter(|v| v.is_finite() && *v > 0.0)
                })
                .collect::<Option<Vec<_>>>()?;
            median(values)
        };
        Some(StorageTail {
            key,
            synchronous_jobs,
            operations_per_repetition,
            p99_rank,
            positions_above_rank,
            published: published.is_some(),
            p50_ms: diagnostic(500, 2),
            p95_ms: diagnostic(950, 20),
            p99_ms,
            p999_ms: diagnostic(999, 1000),
        })
    })
}

fn cycle_diagnostics(
    cycle: u32,
    modules: &[&ModuleResult],
    planned: &BTreeSet<&str>,
    complete_for_retention: bool,
    profile: Profile,
) -> CycleDiagnostics {
    let mut missing = planned.clone();
    let mut cancelled = BTreeSet::new();
    let mut failed = BTreeSet::new();
    let mut load = BTreeSet::new();
    let mut tails = Vec::new();
    let mut calibration = Vec::new();
    let mut write_windows = Vec::new();
    let mut memory_plan = None;
    let mut web_capacity = None;
    let mut web_latency = None;
    let mut pgbench_timing = Vec::new();
    for module in modules {
        let id = module.module.id.as_str();
        match module.status {
            ModuleStatus::Completed | ModuleStatus::Degraded => {
                missing.remove(id);
                tails.extend(storage_tails(module));
                calibration.extend(crate::evidence::storage_calibration(module, profile));
                write_windows.extend(storage_write_windows(module));
                if id == "memory.bandwidth" {
                    memory_plan = MemoryPlan::recorded(module);
                }
                if id == "web.static" {
                    web_capacity = crate::evidence::capacity_diagnostics(module);
                    web_latency = crate::evidence::latency_diagnostics(module);
                }
                if id == "database.oltp" {
                    pgbench_timing = crate::pgbench_timing_diagnostics(module);
                }
            }
            ModuleStatus::Cancelled => {
                cancelled.insert(id.to_owned());
            }
            ModuleStatus::Failed => {
                failed.insert(id.to_owned());
            }
            ModuleStatus::Skipped => {}
        }
        if module
            .warnings
            .iter()
            .any(|w| w.code == WarningCode::ExternalLoad)
        {
            load.insert(id.to_owned());
        }
    }
    CycleDiagnostics {
        cycle,
        complete_for_retention,
        missing_modules: missing.into_iter().map(str::to_owned).collect(),
        cancelled_modules: cancelled.into_iter().collect(),
        failed_modules: failed.into_iter().collect(),
        external_load_modules: load.into_iter().collect(),
        storage_tails: tails,
        storage_calibration: calibration,
        storage_write_windows: write_windows,
        memory_plan,
        web_capacity,
        web_latency,
        pgbench_timing,
    }
}

/// Describe the observations in a bundle. Callers display verification and
/// eligibility separately. This function neither trusts nor writes a verdict.
pub fn performance_diagnostics(bundle: &Bundle) -> PerformanceDiagnostics {
    let model = ScoringModel::for_version(&bundle.scores.scoring_model);
    let mut cycles: BTreeMap<u32, Vec<&ModuleResult>> = BTreeMap::new();
    for range in &bundle.telemetry.cycle_windows {
        cycles.entry(range.cycle).or_default();
    }
    let planned: BTreeSet<_> = bundle.run.modules.iter().map(|m| m.id.as_str()).collect();
    let mut missing = planned.clone();
    let mut groups: BTreeMap<(&str, &str), Vec<_>> = BTreeMap::new();
    for module in &bundle.modules {
        cycles.entry(module.cycle).or_default().push(module);
        if !matches!(
            module.status,
            ModuleStatus::Completed | ModuleStatus::Degraded
        ) {
            continue;
        }
        let id = module.module.id.as_str();
        if !module.metrics.is_empty() {
            missing.remove(id);
        }
        for metric in &module.metrics {
            groups
                .entry((id, &metric.key))
                .or_default()
                .push((module, metric));
        }
    }
    let across_cycles = bundle.run.profile == Profile::Endurance
        || bundle.run.cycle_target_minutes.is_some()
        || cycles.keys().any(|cycle| *cycle != 0);
    // Reuse the scorer's exact complete-cycle windows for retention. Spread
    // also shows measured points in cycles that missed a different module.
    let (complete, sustained) = sustained::analyse_with_cycles(&bundle.modules);
    let coverage = crate::evidence::comparison_coverage(bundle);
    let aggregate_comparable = coverage.as_ref().is_ok_and(|c| {
        c.changed.is_empty()
            && c.incomplete.is_empty()
            && c.undersampled_tails.is_empty()
            && c.unresolved_tails.is_empty()
            && c.unresolved_cache.is_empty()
            && c.unresolved_network.is_empty()
            && c.idle_web.is_empty()
            && c.unresolved_web.is_empty()
    });
    let mut metrics = Vec::with_capacity(groups.len());
    let mut dip_rows = Vec::new();
    let mut scratch = Vec::new();
    let mut values = Vec::new();
    for ((id, name), mut entries) in groups {
        let key = format!("{id}/{name}");
        entries.sort_by_key(|(module, _)| module.cycle);
        let (first, metric) = entries[0];
        let anchor = model
            .as_ref()
            .and_then(|model| model.reference.get(first.module.id.as_str(), &metric.key));
        let consistent_series = coverage.as_ref().is_ok_and(|c| {
            let id = first.module.id.as_str();
            !c.changed.contains(id)
                && (!across_cycles || !c.incomplete.contains(id))
                && !(id == "storage.mixed"
                    && (c.unresolved_tails.contains(metric.key.as_str())
                        || c.undersampled_tails.contains(metric.key.as_str())))
                && !(id == "database.cache" && c.unresolved_cache.contains(metric.key.as_str()))
                && !(id == "network.transfer" && c.unresolved_network.contains(metric.key.as_str()))
                && !(id == "web.static"
                    && (c.idle_web.contains_key(metric.key.as_str())
                        || c.unresolved_web.contains(metric.key.as_str())
                        || (metric.key.starts_with("latency.")
                            && c.idle_web.contains_key("requests.small_keepalive"))))
        }) && anchor.is_none_or(|a| a.direction == metric.direction)
            && entries.iter().all(|(m, k)| {
                m.module.version == first.module.version
                    && k.unit == metric.unit
                    && k.direction == metric.direction
            })
            && entries
                .windows(2)
                .all(|pair| pair[0].0.cycle != pair[1].0.cycle);
        let mut points = Vec::with_capacity(if across_cycles { entries.len() } else { 0 });
        let mut usable_samples = 0;
        let mut failed_samples = 0;
        let mut unlocated_failures = 0;
        let mut summary_only_series = 0;
        let mut within_cycles_checked = 0;
        let mut within_cycle_signals = 0;
        let mut within_retention = Vec::new();
        let mut degraded_cycles = 0;
        let mut full_counts = true;
        for &(module, current) in &entries {
            let prior_failures = failed_samples;
            if module.status == ModuleStatus::Degraded {
                degraded_cycles += 1;
            }
            summary_only_series += usize::from(current.samples.is_empty());
            let (missing, positions) = crate::evidence::service_attempts(module, current);
            let unknown = missing != 0 && positions.is_none();
            if unknown {
                unlocated_failures += missing;
            }
            failed_samples += missing;
            values.clear();
            // A partial HTTP response set measures only survivors. Preserve all
            // windows in the cycle detail but leave a gap at the original
            // position when estimating a change in service latency.
            let web = matches!(
                current.key.as_str(),
                "latency.small_mean" | "latency.small_p99"
            )
            .then(|| crate::evidence::latency_diagnostics(module))
            .flatten();
            // The original producer numbered warm-ups and measurements
            // together. Translate a verified contiguous global sequence
            // to measured positions without closing gaps in newer traces.
            let warmups = current.samples.iter().take_while(|s| s.warmup).count();
            let global = warmups > 0
                && current
                    .samples
                    .iter()
                    .enumerate()
                    .all(|(i, s)| i == s.rep as usize && s.warmup == (i < warmups));
            for sample in current.samples.iter().filter(|s| !s.warmup) {
                let eligible = web.as_ref().is_none_or(|web| {
                    web.repetitions.get(sample.rep as usize).is_some_and(|r| {
                        r.rep == sample.rep
                            && !r.saturated
                            && r.errors == 0
                            && (current.key != "latency.small_p99" || r.completed >= 100)
                    })
                });
                if eligible && sample.value.is_finite() && sample.value > 0.0 {
                    let rep = sample.rep as usize - if global { warmups } else { 0 };
                    let position = positions
                        .as_ref()
                        .and_then(|p| p.get(rep))
                        .copied()
                        .unwrap_or(rep);
                    values.push((position, sample.value));
                } else {
                    failed_samples += 1;
                }
            }
            usable_samples += values.len();
            full_counts &= !values.is_empty() && values.len() == current.summary.n;
            if across_cycles {
                if current.value.is_finite() && current.value > 0.0 && current.summary.n > 0 {
                    points.push((module.cycle as usize, current.value));
                }
                if values.len() >= MIN_SERIES {
                    within_cycles_checked += 1;
                    within_cycle_signals += usize::from(
                        ranked_spread(&values, &mut scratch, unknown)
                            .is_some_and(|s| s.needs_review()),
                    );
                    if consistent_series && !unknown {
                        if let Some(ratio) = short_windows(&values, failed_samples - prior_failures)
                            .and_then(|w| {
                                short_retention(&values, &w, current.direction, &mut scratch)
                            })
                        {
                            within_retention.push(ratio);
                        }
                    }
                }
            } else {
                points = std::mem::take(&mut values);
            }
        }
        let unknown_positions = !across_cycles && unlocated_failures > 0;
        let short_windows = if across_cycles || unknown_positions {
            None
        } else {
            short_windows(&points, failed_samples)
        };
        let cycle_windows = cycle_windows(&complete, &points);
        let retention =
            if !consistent_series || cycle_windows.as_ref().is_some_and(|w| !w.complete()) {
                None
            } else if across_cycles {
                sustained
                    .as_ref()
                    .and_then(|s| s.by_metric.get(&key).copied())
            } else {
                short_windows
                    .as_ref()
                    .and_then(|w| short_retention(&points, w, metric.direction, &mut scratch))
            };
        let before_first_complete = complete.first().and_then(|&first_cycle| {
            let &(earliest, _) = points.first()?;
            if !across_cycles || !consistent_series || earliest >= first_cycle as usize {
                return None;
            }
            compare_endpoints(&[earliest as u32, first_cycle], &points, metric.direction)
        });
        let after_scored_cycle = complete.last().and_then(|&scored| {
            let &(last, value) = points.last()?;
            if !across_cycles || !consistent_series || last <= scored as usize {
                return None;
            }
            let &(_, baseline) = points.iter().find(|(index, _)| *index == scored as usize)?;
            Some((
                last as u32,
                performance_ratio(baseline, value, metric.direction)?,
            ))
        });
        // Only the cycle-safe workloads have replayable per-cycle samples.
        // A summary-only result cannot support a link to its repetitions.
        if across_cycles
            && consistent_series
            && full_counts
            && failed_samples == 0
            && matches!(id, "cpu.mixed" | "memory.bandwidth" | "storage.mixed")
            && crate::evidence::stream::sequential(first)
        {
            let readings = entries.into_iter().filter_map(|(module, current)| {
                (current.value.is_finite() && current.value > 0.0).then_some(dips::Reading {
                    cycle: module.cycle,
                    median: current.value,
                    samples: &current.samples,
                    degraded: module.status == ModuleStatus::Degraded,
                })
            });
            dip_rows.extend(dips::screen(
                &key,
                &complete,
                readings,
                metric.direction,
                &mut scratch,
            ));
        }
        metrics.push(MetricDiagnostics {
            key,
            category: anchor.map(|a| a.category),
            consistent_series,
            observations: if across_cycles {
                // Entries were sorted above. Invalid duplicates still count once.
                usize::from(!points.is_empty())
                    + points.windows(2).filter(|w| w[0].0 != w[1].0).count()
            } else {
                usable_samples
            },
            usable_samples,
            failed_samples,
            unlocated_failures,
            short_windows,
            cycle_windows,
            summary_only_series,
            degraded_cycles,
            retention,
            complete_endpoints: if across_cycles && consistent_series {
                compare_endpoints(&complete, &points, metric.direction)
            } else {
                None
            },
            aggregate_without_metric: None,
            before_first_complete,
            after_scored_cycle,
            spread: if consistent_series {
                located_spread(&points, unknown_positions)
            } else {
                None
            },
            within_cycles_checked,
            within_cycle_signals,
            within_cycle_retention: WithinCycleRetention::summarize(within_retention),
        });
    }

    // Preserve the order of the published keys, including category ties.
    // For example "cpu.mixed/x" precedes "cpu/x" in the combined spelling.
    metrics.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    let comparable = sustained.as_ref().filter(|_| {
        aggregate_comparable
            && metrics
                .iter()
                .filter_map(|m| m.cycle_windows.as_ref())
                .all(WindowCoverage::complete)
    });
    // Do not calculate leave-one-out sensitivity against a withheld aggregate.
    if let Some(s) = comparable.filter(|s| s.by_metric.len() > 1) {
        let sum = s.by_metric.values().map(|v| v.ln()).sum::<f64>();
        let n = (s.by_metric.len() - 1) as f64;
        for m in &mut metrics {
            m.aggregate_without_metric = m.retention.and_then(|r| {
                let value = ((sum - r.ln()) / n).exp();
                (value.is_finite() && value > 0.0).then_some(value)
            });
        }
    }
    let mut categories = Vec::new();
    for category in CategoryKey::ALL {
        let members: Vec<_> = metrics
            .iter()
            .filter(|m| m.category == Some(category))
            .collect();
        if members.is_empty() {
            continue;
        }
        let compared: Vec<_> = members
            .iter()
            .filter_map(|m| m.retention.map(|r| (&m.key, r)))
            .collect();
        let worst = compared.iter().min_by(|a, b| a.1.total_cmp(&b.1));
        // A storage p99 can be missing for the entire run. A denominator
        // formed only from survivors would imply complete tail coverage.
        let withheld = coverage
            .as_ref()
            .ok()
            .into_iter()
            .flat_map(|c| c.undersampled_tails.union(&c.unresolved_tails))
            .filter(|key| {
                model
                    .as_ref()
                    .and_then(|m| m.reference.get("storage.mixed", key))
                    .is_some_and(|anchor| anchor.category == category)
                    && !members
                        .iter()
                        .any(|m| m.key.strip_prefix("storage.mixed/") == Some(**key))
            })
            .count();
        categories.push(CategoryDiagnostics {
            category,
            metric_count: members.len() + withheld,
            compared_metrics: compared.len(),
            median_retention: median(compared.iter().map(|p| p.1).collect()),
            worst_retention: worst.map(|p| p.1),
            worst_metric: worst.map(|p| p.0.clone()),
            screened_metrics: members
                .iter()
                .filter(|m| {
                    m.within_cycles_checked > 0
                        || m.spread.as_ref().is_some_and(|s| s.middle_ratio.is_some())
                })
                .count(),
            spread_signals: members
                .iter()
                .filter(|m| {
                    m.within_cycle_signals > 0
                        || m.spread.as_ref().is_some_and(SeriesSpread::needs_review)
                })
                .count(),
        });
    }
    PerformanceDiagnostics {
        conditions: bundle.run.conditions(),
        interrupted_attempts: crate::interrupted_attempts(bundle),
        variation: model.as_ref().and_then(|m| m.variation(&bundle.modules)),
        across_cycles,
        cpu_scaling: coverage
            .as_ref()
            .ok()
            .and_then(|c| crate::evidence::scaling(bundle, c)),
        observed_cycles: cycles.len(),
        changed_modules: coverage
            .as_ref()
            .into_iter()
            .flat_map(|c| c.changed.iter().copied())
            .map(str::to_owned)
            .collect(),
        incomplete_modules: coverage
            .into_iter()
            .filter(|_| across_cycles)
            .flat_map(|c| c.incomplete)
            .map(str::to_owned)
            .collect(),
        cycles: cycles
            .into_iter()
            .map(|(index, modules)| {
                cycle_diagnostics(
                    index,
                    &modules,
                    &planned,
                    complete.binary_search(&index).is_ok(),
                    bundle.run.workload_profile.unwrap_or(bundle.run.profile),
                )
            })
            .collect(),
        aggregate_retention: comparable.map(|s| s.retention),
        cycle_dips: CycleDips::from_rows(&complete, dip_rows),
        retention_cycles: sustained.map(|s| s.cycles),
        missing_modules: missing.into_iter().map(str::to_owned).collect(),
        categories,
        metrics,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::bundle::CycleWindow;
    use crate::diagnosis::{diagnose_cycles, SustainedSignal};
    use darcbench_inventory::TelemetrySnapshot;
    use darcbench_protocol::{stats::summarize, Metric, MetricSample};

    const CORPUS: [&str; 6] = [
        include_str!("../../../corpus/2026-08/run_091150b5bd82f17a78f8b500771d65c8.json"),
        include_str!("../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json"),
        include_str!("../../../corpus/2026-08/run_74bbe75ac71300e484bfb5516d334761.json"),
        include_str!("../../../corpus/2026-08/run_80a1e5d06694a48bf4f64fa406993fd6.json"),
        include_str!("../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"),
        include_str!("../../../corpus/2026-08/run_f63fb2c08a39402f8b0cafd8c24491b9.json"),
    ];

    fn series(metric: &mut Metric, values: &[f64]) {
        metric.samples = values
            .iter()
            .enumerate()
            .map(|(rep, value)| MetricSample {
                rep: rep as u32,
                warmup: false,
                value: *value,
                duration_ms: 100.0,
            })
            .collect();
        metric.summary = summarize(values).expect("series");
        metric.value = metric.summary.median;
        metric.outliers.clear();
    }

    #[test]
    fn one_memory_plan_requires_unchanged_measurements_and_domains() {
        use crate::evidence::contract_tests::fixture;
        let cpu = fixture("cpu.mixed");
        let mut memory = fixture("memory.bandwidth");
        let mut rows = vec![cpu];
        assert_eq!(MemoryPlan::common(&rows), None);
        rows.push(memory.clone());
        let plan = MemoryPlan::common(&rows).unwrap();
        assert!(plan.cache_review.is_none());
        memory.cycle += 1;
        memory.status = ModuleStatus::Completed;
        rows.push(memory.clone());
        assert_eq!(MemoryPlan::common(&rows).as_ref(), Some(&plan));
        for key in [
            "cache_domains",
            "cache_review",
            "threads",
            "plan",
            "calibration_policy",
        ] {
            let mut changed = rows.clone();
            changed[2]
                .context
                .insert(key.to_string(), serde_json::json!("changed"));
            assert_eq!(MemoryPlan::common(&changed), None, "{key}");
            changed[2].status = ModuleStatus::Failed;
            assert_eq!(MemoryPlan::common(&changed).as_ref(), Some(&plan));
        }
        rows[2].module.version = "3.1.2".into();
        assert_eq!(MemoryPlan::common(&rows), None);
        assert!(MemoryPlan::common(&rows[2..]).is_some());
        rows[2].module.version = "3.1.1".into();
        assert_eq!(MemoryPlan::common(&rows[2..]), None);
    }

    fn fixture() -> Bundle {
        let mut bundle: Bundle = serde_json::from_str(CORPUS[0]).unwrap();
        bundle.run.modules.truncate(1);
        bundle.modules.truncate(1);
        bundle.modules[0].status = ModuleStatus::Completed;
        bundle.signature = None;
        bundle
    }

    fn cycle_fixture(count: usize) -> Bundle {
        let mut b = crate::evidence::io_tests::comparable_cycles();
        b.run.modules.swap(0, 1);
        b.modules.swap(0, 1);
        b.run.modules.truncate(count);
        b.modules.truncate(count);
        b.telemetry.cycle_windows.clear();
        b.run.profile = Profile::Endurance;
        b
    }

    #[test]
    fn deterministic_short_series_separate_order_spread_and_extremes() {
        use Separation::{RepeatedSwitches, SingleTransition};
        let mut b = fixture();
        b.modules[0].metrics.truncate(1);
        for (values, retained, full, middle, pattern) in [
            ([100.0; 7], 1.0, 1.0, 1.0, None),
            (
                [100., 90., 80., 70., 60., 50., 40.],
                45.0 / 95.0,
                2.5,
                1.8,
                None,
            ),
            (
                [100., 100., 100., 500., 100., 100., 100.],
                1.0,
                5.0,
                1.0,
                None,
            ),
            (
                [100., 100., 100., 100., 50., 50., 50.],
                0.5,
                2.0,
                2.0,
                Some(SingleTransition),
            ),
            (
                [100., 50., 100., 50., 100., 50., 100.],
                1.0,
                2.0,
                2.0,
                Some(RepeatedSwitches),
            ),
        ] {
            series(&mut b.modules[0].metrics[0], &values);
            let before = b.modules[0].metrics[0].samples.clone();
            let d = performance_diagnostics(&b);
            assert_eq!(before, b.modules[0].metrics[0].samples);
            let m = &d.metrics[0];
            let s = m.spread.as_ref().unwrap();
            assert_eq!(s.full_ratio, full);
            assert_eq!(s.middle_ratio, Some(middle));
            assert_eq!(s.separation, pattern);
            assert_eq!(m.retention, Some(retained));
            assert_eq!(d.categories[0].spread_signals, usize::from(middle > 1.0));
            if pattern.is_some() {
                assert!(!b.modules[0].metrics[0].summary.is_unstable(0.15));
                assert_eq!(
                    s.adjacent_ratio,
                    Some(if pattern == Some(RepeatedSwitches) {
                        2.0
                    } else {
                        1.0
                    })
                );
            }
        }
    }

    #[test]
    fn renumbered_service_successes_do_not_establish_temporal_adjacency() {
        for (id, key, missing) in [
            ("wordpress.site", "origin.warm", 4),
            ("deployment.container", "startup.cold", 2),
        ] {
            let mut b = fixture();
            let m = &mut b.modules[0];
            m.module.id = darcbench_protocol::ModuleId::new(id).unwrap();
            m.module.version = "1.0.1".into();
            m.status = ModuleStatus::Degraded;
            b.run.modules[0] = m.module.clone();
            m.metrics.truncate(1);
            let metric = &mut m.metrics[0];
            metric.key = key.into();
            metric.direction = Direction::LowerIsBetter;
            metric.unit = "ms".into();
            series(metric, &[100., 50., 100., 50., 100.]);
            let d = performance_diagnostics(&b);
            let m = &d.metrics[0];
            assert_eq!(
                (m.observations, m.failed_samples, m.unlocated_failures),
                (5, missing, missing)
            );
            let spread = m.spread.as_ref().unwrap();
            assert_eq!(spread.full_ratio, 2.0);
            assert!(m.retention.is_none());
            assert!(spread.adjacent_ratio.is_none() && spread.separation.is_none());
            series(
                &mut b.modules[0].metrics[0],
                &[100., 50., 100., 50., 100., 50., 100., 50., 100.][..5 + missing],
            );
            let full = performance_diagnostics(&b);
            assert_eq!(full.metrics[0].failed_samples, 0);
            assert!(full.metrics[0].retention.is_some());
            assert!(full.metrics[0]
                .spread
                .as_ref()
                .unwrap()
                .separation
                .is_some());
        }
    }

    #[test]
    fn warmups_failed_attempts_and_missing_evidence_do_not_manufacture_precision() {
        let mut b = fixture();
        b.modules[0].metrics.truncate(1);
        let m = &mut b.modules[0].metrics[0];
        series(m, &[9999., 50., 0., 100.]);
        m.samples[0].warmup = true;
        let d = performance_diagnostics(&b);
        let m = &d.metrics[0];
        assert_eq!((m.observations, m.failed_samples), (2, 1));
        assert!(m.retention.is_none());
        assert!(m.spread.as_ref().unwrap().adjacent_ratio.is_none());
        assert_eq!(d.categories[0].screened_metrics, 0);
        b.modules[0].metrics[0].samples.clear();
        let d = performance_diagnostics(&b);
        assert_eq!(d.metrics[0].summary_only_series, 1);
        assert!(d.metrics[0].spread.is_none());
        b.modules[0].status = ModuleStatus::Failed;
        let d = performance_diagnostics(&b);
        assert_eq!(d.missing_modules, ["cpu.mixed"]);
        assert!(d.metrics.is_empty() && d.categories.is_empty());
    }

    #[test]
    fn web_ranks_count_successes_and_keep_failed_and_saturated_windows() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        use serde_json::json;
        let mut b = quick_bundle(fixture("web.static"));
        let series = &mut b.modules[0].context.get_mut("latency_attempts").unwrap();
        for (rep, n) in [0_u64, 99, 100, 199, 200].into_iter().enumerate() {
            let row = &mut series[rep + 1];
            row["scheduled"] = json!(200);
            row["completed"] = json!(n);
            row["errors"] = json!(200 - n);
            row["saturated"] = json!(n < 190);
            row["p99_less"] = json!(n.saturating_sub(3));
            row["p99_equal"] = json!(n.min(if n == 200 { 1 } else { 3 }));
        }
        let report = performance_diagnostics(&b);
        let web = report.cycles[0].web_latency.as_ref().unwrap();
        assert_eq!((web.offered_rate_per_s, web.load_share), (500.0, 0.125));
        let windows = &web.repetitions;
        assert_eq!(windows.len(), 5);
        assert!(windows[0].p99.is_none() && windows[0].saturated);
        assert_eq!((windows[0].rep, windows[0].errors), (0, 200));
        for (i, (rank, above, slower)) in [(99, 0, 0), (99, 1, 0), (198, 1, 0), (198, 2, 2)]
            .into_iter()
            .enumerate()
        {
            let tail = windows[i + 1].p99.as_ref().unwrap();
            assert_eq!(
                (tail.rank, tail.positions_above_rank, tail.strictly_slower),
                (rank, above, slower)
            );
        }
        b.modules[0].context.get_mut("latency_attempts").unwrap()[2]["p99_equal"] = json!(u64::MAX);
        assert!(performance_diagnostics(&b).cycles[0].web_latency.is_none());
        for input in CORPUS {
            let historical: Bundle = serde_json::from_str(input).unwrap();
            assert!(performance_diagnostics(&historical)
                .cycles
                .iter()
                .all(|c| c.web_latency.is_none()));
        }
    }

    #[test]
    fn storage_rank_positions_cover_thin_samples_and_integer_boundaries() {
        let mut b = fixture();
        b.run.profile = Profile::Endurance;
        b.modules.clear();
        for (cycle, n) in [99, 100, 199, 200].into_iter().enumerate() {
            let mut module = crate::evidence::io_tests::storage_fixture(n);
            module.cycle = cycle as u32;
            b.modules.push(module);
        }
        b.run.modules = vec![b.modules[0].module.clone()];
        let diagnostics = performance_diagnostics(&b);
        assert_eq!(diagnostics.cycles.len(), 4);
        for (cycle, (ops, rank, above)) in [(99, 99, 0), (100, 99, 1), (199, 198, 1), (200, 198, 2)]
            .into_iter()
            .enumerate()
        {
            let tails = &diagnostics.cycles[cycle].storage_tails;
            assert_eq!(tails.len(), 2);
            assert_eq!(tails[0].key, "latency_read_4k.p99");
            assert_eq!(tails[1].key, "latency_write_4k.p99");
            for tail in tails {
                assert_eq!(tail.operations_per_repetition, ops);
                assert_eq!(tail.p99_rank, rank);
                assert_eq!(tail.positions_above_rank, above);
                assert_eq!(tail.published, ops >= 100);
            }
        }
        let mut module = b.modules.pop().unwrap();
        module.context["io_counts"]["random_read_4k.qd1"]["p99_rank"] = u64::MAX.into();
        module.context["io_counts"]["random_write_4k.qd1"]["synchronous_jobs"] = 16.into();
        assert_eq!(storage_tails(&module).count(), 0);
        assert_eq!(storage_tails(&b.modules[0]).count(), 2);
        b.modules[0].module.version = "1.0.0".into();
        assert_eq!(storage_tails(&b.modules[0]).count(), 0);
    }

    #[test]
    fn quick_write_windows_disclose_reversals_and_preserve_the_recorded_check() {
        use crate::evidence::io_tests::{bound_storage, quick_bundle};
        let mut module = bound_storage(100);
        let write = "sequential_write.qd1";
        let sync = "latency_fsync.mean";
        for (key, values, retained) in [
            (write, [100.0, 80.0, 90.0, 125.0, 64.0], 0.64),
            (sync, [7.0, 3.0, 4.0, 10.0, 10.0], 0.70),
        ] {
            let metric = module.metrics.iter_mut().find(|m| m.key == key).unwrap();
            series(metric, &values);
            let mut warmup = metric.samples[0].clone();
            warmup.warmup = true;
            warmup.value = 12345.0;
            metric.samples.insert(0, warmup);
            module.context.get_mut("short_run_retention_ratio").unwrap()[key] = retained.into();
        }
        let b = quick_bundle(module);
        let before = b.digest().unwrap();
        let report = performance_diagnostics(&b);
        assert_eq!(b.digest().unwrap(), before);
        let rows = &report.cycles[0].storage_write_windows;
        assert_eq!(rows.len(), 5);
        let a = rows.iter().find(|r| r.key == write).unwrap();
        assert_eq!(
            (a.repetitions, a.workload_width, a.diagnostic_width),
            (5, 1, 2)
        );
        assert_eq!((a.workload_ratio, a.diagnostic_ratio), (0.64, 1.05));
        assert!(a.opposite_directions && a.threshold_disagreement);
        let b_sync = rows.iter().find(|r| r.key == sync).unwrap();
        assert_eq!(
            (b_sync.workload_ratio, b_sync.diagnostic_ratio),
            (0.70, 0.50)
        );
        assert!(!b_sync.opposite_directions && b_sync.threshold_disagreement);

        let mut m = b.modules[0].clone();
        for metric in &mut m.metrics {
            series(metric, &[1.0; 7]);
        }
        assert_eq!(storage_write_windows(&m).count(), 0);
        let mut m = b.modules[0].clone();
        m.module.version = "2.0.0".into();
        assert_eq!(storage_write_windows(&m).count(), 0);
    }

    #[test]
    fn an_incomplete_tail_window_does_not_turn_the_surviving_rank_into_stable_retention() {
        use crate::evidence::io_tests::{bound_storage, quick_bundle};
        let mut b = quick_bundle(bound_storage(100));
        b.run.profile = Profile::Endurance;
        b.run.workload_profile = Some(Profile::Endurance);
        b.modules = (0..6)
            .map(|cycle| {
                let mut m = bound_storage(if cycle == 5 { 99 } else { 100 });
                m.cycle = cycle;
                m
            })
            .collect();
        let env = b.comparison_environment();
        assert!(crate::bundle::attach_comparability_records(
            &mut b.modules,
            &b.meta,
            &env,
            &|_| {
                crate::evidence::comparability_keys("storage.mixed", "3.1.2")
                    .unwrap()
                    .iter()
                    .map(|k| (*k).to_owned())
                    .collect()
            }
        )
        .is_empty());
        let original = sustained::analyse(&b.modules).unwrap();
        let key = "storage.mixed/latency_read_4k.p99";
        assert_eq!(original.by_metric[key], 1.0);
        let report = performance_diagnostics(&b);
        let tail = report.metrics.iter().find(|m| m.key == key).unwrap();
        assert_eq!(tail.observations, 5);
        assert_eq!(
            tail.cycle_windows,
            Some(WindowCoverage {
                width: 2,
                opening_successes: 2,
                closing_successes: 1
            })
        );
        assert_eq!(tail.retention, None);
        assert!(report.aggregate_retention.is_none());
        assert!(report
            .metrics
            .iter()
            .all(|m| m.aggregate_without_metric.is_none()));
        assert_eq!(report.categories[0].compared_metrics, 8);
        assert_eq!(sustained::analyse(&b.modules).unwrap(), original);
    }

    #[test]
    fn diagnostic_order_uses_the_full_key_and_counts_each_cycle_once() {
        let mut b = fixture();
        b.run.profile = Profile::Endurance;
        let mut m = b.modules[0].clone();
        m.metrics.truncate(1);
        let metric = &mut m.metrics[0];
        metric.key = "a/b".to_owned();
        series(metric, &[10., 10., 10., 20., 20.]);
        b.modules.clear();
        for (id, cycle) in [
            ("cpu", u32::MAX),
            ("cpu.mixed", 0),
            ("cpu", 2),
            ("cpu.mixed.ax", 1),
            ("cpu", 2),
        ] {
            m.module.id = id.parse().unwrap();
            m.cycle = cycle;
            b.modules.push(m.clone());
        }
        let d = performance_diagnostics(&b);
        assert_eq!(
            d.metrics.iter().map(|m| m.key.as_str()).collect::<Vec<_>>(),
            ["cpu.mixed.ax/a/b", "cpu.mixed/a/b", "cpu/a/b"]
        );
        assert_eq!(d.metrics[2].observations, 2);
        assert_eq!(d.metrics[2].usable_samples, 15);
        assert!(!d.metrics[2].consistent_series);
        assert!(d.metrics[2].retention.is_none());
    }

    #[test]
    fn within_cycle_scratch_preserves_gaps_and_does_not_reuse_old_values() {
        let mut scratch = Vec::new();
        for (n, changed, gap, unknown) in [
            (120, true, false, false),
            (5, false, false, false),
            (7, true, true, false),
            (5, true, false, true),
            (5, true, false, false),
        ] {
            let points = (0..n)
                .map(|i| {
                    let high = i >= n / 2;
                    (
                        i + usize::from(gap && high),
                        if high && changed { 2. } else { 1. },
                    )
                })
                .collect::<Vec<_>>();
            let ranked = ranked_spread(&points, &mut scratch, unknown).unwrap();
            let complete = located_spread(&points, unknown).unwrap();
            assert_eq!(ranked.needs_review(), changed);
            assert_eq!(ranked.separation.is_some(), changed && !gap && !unknown);
            assert_eq!(ranked.separation, complete.separation);
            assert_eq!(ranked.middle_ratio, complete.middle_ratio);
            assert_eq!(ranked.full_ratio, complete.full_ratio);
            assert_eq!(complete.adjacent_ratio.is_some(), !unknown);
        }
    }

    #[test]
    fn window_coverage_respects_partial_cycle_numbers_and_middle_gaps() {
        let complete = [1, 3, 4, 5, 8, 11];
        let points = |ids: &[usize]| ids.iter().map(|&i| (i, 1.0)).collect::<Vec<_>>();
        assert_eq!(cycle_windows(&complete, &points(&[0, 2, 7, 9, 10])), None);
        assert_eq!(
            cycle_windows(&complete, &points(&[0, 3, 4, 5, 8, 11])),
            Some(WindowCoverage {
                width: 2,
                opening_successes: 1,
                closing_successes: 2,
            })
        );
        assert!(cycle_windows(&complete, &points(&[1, 3, 8, 11]))
            .unwrap()
            .complete());
        assert!(!cycle_windows(&complete, &points(&[5])).unwrap().complete());
        assert_eq!(
            cycle_windows(&complete, &points(&[1, 1, 11, 11])),
            Some(WindowCoverage {
                width: 2,
                opening_successes: 1,
                closing_successes: 1
            })
        );
        assert!(cycle_windows(&[1], &points(&[1])).is_none());
    }

    #[test]
    fn storage_diagnostics_never_fill_in_an_absent_percentile() {
        let mut b = fixture();
        b.modules = vec![crate::evidence::io_tests::quantile_fixture(1000)];
        let d = performance_diagnostics(&b);
        assert_eq!(d.metrics.len(), 10);
        for t in &d.cycles[0].storage_tails {
            assert_eq!(t.p50_ms, Some(0.02));
            assert_eq!(t.p95_ms, Some(0.04));
            assert_eq!(t.p99_ms, Some(0.06));
            assert_eq!(t.p999_ms, Some(0.08));
        }
        b.modules[0] = crate::evidence::io_tests::quantile_fixture(999);
        let d = performance_diagnostics(&b);
        assert!(d.cycles[0].storage_tails[0].p999_ms.is_none());
        b.modules[0] = crate::evidence::io_tests::storage_fixture(100);
        let d = performance_diagnostics(&b);
        let legacy = &d.cycles[0].storage_tails[0];
        assert!(legacy.p50_ms.is_none() && legacy.p95_ms.is_none() && legacy.p999_ms.is_none());
        assert_eq!(legacy.p99_ms, Some(0.75));
    }

    #[test]
    fn one_variable_latency_can_move_the_aggregate_across_the_decline_floor() {
        let mut b = cycle_fixture(1);
        let first = &mut b.modules[0];
        let base = first.metrics[0].clone();
        first.metrics = (0..33)
            .map(|i| {
                let mut current = base.clone();
                current.key = format!("test_latency_{i}");
                current.direction = Direction::LowerIsBetter;
                series(&mut current, &[1.0; 5]);
                current
            })
            .collect();
        let mut last = first.clone();
        last.cycle = 1;
        series(&mut last.metrics[0], &[10.0; 5]);
        b.modules.push(last);
        let before = b.modules.clone();
        let d = performance_diagnostics(&b);
        assert_eq!(b.modules, before);
        let retained = d.aggregate_retention.unwrap();
        assert!((retained - 0.1_f64.powf(1.0 / 33.0)).abs() < 1e-12);
        assert!(retained < sustained::RETENTION_FLOOR);
        for metric in &d.metrics {
            let expected = if metric.key.ends_with("_0") {
                1.0
            } else {
                0.1_f64.powf(1.0 / 32.0)
            };
            assert!((metric.aggregate_without_metric.unwrap() - expected).abs() < 1e-12);
        }
        for module in &mut b.modules {
            module.metrics.truncate(1);
        }
        let d = performance_diagnostics(&b);
        assert_eq!(d.metrics[0].retention, Some(0.1));
        assert!(d.metrics[0].aggregate_without_metric.is_none());
        b.modules.pop();
        let d = performance_diagnostics(&b);
        assert!(d.aggregate_retention.is_none() && d.metrics[0].aggregate_without_metric.is_none());
    }

    #[test]
    fn a_recovered_middle_drop_is_independent_of_retention_and_requires_comparable_samples() {
        let mut b = cycle_fixture(1);
        let base = b.modules.pop().unwrap();
        for cycle in (0..12).rev() {
            let mut module = base.clone();
            module.cycle = cycle;
            module.metrics.truncate(2);
            let first = if (5..=6).contains(&cycle) { 75. } else { 100. };
            let second = if cycle == 7 { 50. } else { 100. };
            series(&mut module.metrics[0], &[first; 5]);
            series(&mut module.metrics[1], &[second; 5]);
            b.modules.push(module);
        }
        let report = performance_diagnostics(&b);
        assert_eq!(report.aggregate_retention, Some(1.));
        let dips = report.cycle_dips.unwrap();
        assert_eq!((dips.opening_cycles, dips.later_cycles), (4, 8));
        assert_eq!(dips.affected().len(), 2);
        assert_eq!(dips.rows[0].longest, Some(CycleRange { first: 5, last: 6 }));
        assert_eq!(dips.rows[1].worst_ratio, 0.5);
        b.modules[0].metrics[1].samples.clear();
        assert_eq!(
            performance_diagnostics(&b).cycle_dips.unwrap().rows.len(),
            1
        );
        b.modules[0].metrics[0].unit = "different".into();
        assert!(performance_diagnostics(&b).cycle_dips.is_none());
    }

    #[test]
    fn distinguish_a_low_repetition_from_a_low_median_and_a_wholly_low_cycle() {
        let mut b = cycle_fixture(1);
        let base = b.modules.pop().unwrap();
        for cycle in 0..9 {
            let mut module = base.clone();
            module.cycle = cycle;
            module.metrics.truncate(1);
            let metric = &mut module.metrics[0];
            let data: &[f64] = match cycle {
                3 => &[94., 95., 95., 101., 102.],
                4 => &[80., 85., 94., 95., 100.],
                5 => &[92., 93., 94., 92., 94., 91., 92.],
                _ => &[100.; 5],
            };
            series(metric, data);
            metric.samples.insert(
                0,
                MetricSample {
                    rep: 0,
                    value: if cycle == 5 { 115. } else { 70. },
                    duration_ms: 1.,
                    warmup: true,
                },
            );
            b.modules.push(module);
        }
        let dips = performance_diagnostics(&b).cycle_dips.unwrap();
        let row = &dips.rows[0];
        assert_eq!(
            (
                row.checked,
                row.any_rep_below,
                row.below,
                row.all_reps_below
            ),
            (6, 3, 2, 1)
        );
        b.modules[5].metrics[0].samples.pop();
        assert!(performance_diagnostics(&b).cycle_dips.is_none());
    }

    #[test]
    fn endpoint_cycles_can_move_while_both_window_medians_stay_constant() {
        for (start, end) in [(200.0, 30.0), (30.0, 200.0)] {
            let mut b = cycle_fixture(1);
            let base = b.modules.pop().unwrap();
            for cycle in (0..15).rev() {
                let mut module = base.clone();
                module.cycle = cycle;
                module.metrics.truncate(1);
                let value = match cycle {
                    0..=1 => start,
                    13..=14 => end,
                    _ => 100.0,
                };
                series(&mut module.metrics[0], &[value; 5]);
                b.modules.push(module);
            }
            let report = performance_diagnostics(&b);
            let m = &report.metrics[0];
            assert_eq!(m.retention, Some(1.0));
            assert_eq!(report.aggregate_retention, Some(1.0));
            let metric = serde_json::to_value(m).unwrap();
            assert_eq!(metric["complete_endpoints"]["opening_cycle"], 0);
            assert_eq!(metric["complete_endpoints"]["closing_cycle"], 14);
            assert_eq!(metric["complete_endpoints"]["ratio"], end / start);
        }
    }

    #[test]
    fn exact_endpoint_cycles_are_required_and_latency_is_inverted() {
        let points = [(0, 5.0), (3, 6.0), (7, 8.0), (8, 9.0)];
        let compare =
            |complete: &[u32]| compare_endpoints(complete, &points, Direction::LowerIsBetter);
        assert_eq!(compare(&[3, 7]).unwrap().ratio, 0.75);
        for missing in [&[3][..], &[1, 3, 7], &[3, 7, 9]] {
            assert!(compare(missing).is_none());
        }
    }

    #[test]
    fn cycle_retention_exposes_a_local_loss_hidden_in_the_global_result() {
        let mut b = cycle_fixture(1);
        let base = b.modules.pop().unwrap();
        // Deliberately reverse storage order. The temporal key is the cycle.
        for cycle in (0..6).rev() {
            let mut module = base.clone();
            module.cycle = cycle;
            for (i, metric) in module.metrics.iter_mut().enumerate() {
                let value = if i == 0 && cycle >= 3 { 70.0 } else { 100.0 };
                series(metric, &[value; 5]);
            }
            if cycle == 2 {
                series(&mut module.metrics[1], &[100., 50., 100., 50., 100.]);
            }
            b.modules.push(module);
        }
        let original_order = b.modules.clone();
        let aggregate = sustained::analyse(&b.modules).unwrap();
        assert!(!aggregate.declined());
        let d = performance_diagnostics(&b);
        assert_eq!(original_order, b.modules);
        assert_eq!(d.retention_cycles, Some(6));
        assert_eq!(d.categories[0].compared_metrics, 10);
        assert_eq!(d.categories[0].median_retention, Some(1.0));
        assert_eq!(d.categories[0].worst_retention, Some(0.7));
        assert_eq!(d.categories[0].spread_signals, 2);
        assert_eq!(
            d.metrics
                .iter()
                .map(|m| m.within_cycle_signals)
                .sum::<usize>(),
            1
        );
        for metric in &d.metrics {
            assert_eq!(
                metric.retention,
                aggregate.by_metric.get(&metric.key).copied()
            );
        }
        b.modules[0].module.version = "incompatible".into();
        let d = performance_diagnostics(&b);
        assert_eq!(d.categories[0].compared_metrics, 0);
        assert!(d.categories[0].median_retention.is_none());
        assert!(d
            .metrics
            .iter()
            .all(|m| !m.consistent_series && m.spread.is_none()));
    }

    #[test]
    fn one_endurance_cycle_never_becomes_a_short_run_comparison() {
        let mut b = fixture();
        b.run.profile = Profile::Endurance;
        let d = performance_diagnostics(&b);
        assert!(d.across_cycles && d.retention_cycles.is_none());
        assert!(d.metrics.iter().all(|m| m.retention.is_none()));
        assert_eq!(d.categories[0].compared_metrics, 0);
        let points = [(0, 1.), (1, 1.), (2, 1.), (3, 2.), (4, 2.)];
        assert_eq!(
            short_retention(
                &points,
                &short_windows(&points, 0).unwrap(),
                Direction::LowerIsBetter,
                &mut Vec::new(),
            ),
            Some(0.5)
        );
    }

    #[test]
    fn identical_cycle_medians_can_hide_opposite_changes_within_every_cycle() {
        for (reverse, expected) in [(false, 70.0 / 120.0), (true, 120.0 / 70.0)] {
            let mut b = cycle_fixture(1);
            let mut shape = b.modules[0].clone();
            shape.metrics.truncate(1);
            let mut values = [140., 100., 100., 100., 40.];
            if reverse {
                values.reverse();
            }
            series(&mut shape.metrics[0], &values);
            b.modules = (0..6)
                .map(|cycle| ModuleResult {
                    cycle,
                    ..shape.clone()
                })
                .collect();
            let d = performance_diagnostics(&b);
            let m = &d.metrics[0];
            assert_eq!(m.retention, Some(1.));
            assert_eq!((m.within_cycle_signals, m.within_cycles_checked), (0, 6));
            let json = serde_json::to_value(m).unwrap();
            let trend = &json["within_cycle_retention"];
            assert_eq!(trend["median"], expected);
            assert_eq!(trend["compared_cycles"], 6);
            assert_eq!(trend["below_floor"], if reverse { 0 } else { 6 });
        }
    }

    #[test]
    fn partial_cycles_stay_visible_without_steering_the_retention_windows() {
        let mut b = cycle_fixture(2);
        let prototypes = b.modules[..2].to_vec();
        b.modules.clear();
        for cycle in 0..5 {
            for (i, mut module) in prototypes.iter().cloned().enumerate() {
                if i == 1 && (cycle == 0 || cycle == 4) {
                    continue;
                }
                module.cycle = cycle;
                module.metrics.truncate(1);
                let value = if cycle == 0 { 500.0 } else { 100.0 };
                series(&mut module.metrics[0], &[value; 5]);
                b.modules.push(module);
            }
        }
        let d = performance_diagnostics(&b);
        assert_eq!(d.observed_cycles, 5);
        assert_eq!(d.retention_cycles, Some(3));
        assert_eq!(d.metrics[0].observations, 5);
        assert_eq!(d.metrics[1].observations, 3);
        assert_eq!(d.metrics[0].spread.as_ref().unwrap().full_ratio, 5.0);
        assert_eq!(d.metrics[0].retention, Some(1.0));
        let json = serde_json::to_value(&d.metrics[0]).unwrap();
        assert_eq!(json["before_first_complete"]["opening_cycle"], 0);
        assert_eq!(json["before_first_complete"]["closing_cycle"], 1);
        assert_eq!(json["before_first_complete"]["ratio"], 0.2);
        series(&mut b.modules[0].metrics[0], &[20.; 5]);
        let d = performance_diagnostics(&b);
        assert_eq!(
            serde_json::to_value(&d.metrics[0]).unwrap()["before_first_complete"]["ratio"],
            5.
        );
        assert_eq!(d.metrics[0].retention, Some(1.));
    }

    #[test]
    fn recorded_gaps_cannot_establish_switches_or_adjacent_changes() {
        let mut b = fixture();
        b.modules[0].metrics.truncate(1);
        let metric = &mut b.modules[0].metrics[0];
        series(metric, &[100., 100., 100., 50., 50.]);
        for sample in &mut metric.samples[3..] {
            sample.rep += 1;
        }
        let diagnostic = performance_diagnostics(&b);
        let series = diagnostic.metrics[0].spread.as_ref().unwrap();
        assert_eq!(series.full_ratio, 2.0);
        assert_eq!(series.middle_ratio, Some(2.0));
        assert_eq!(series.separation, None);
        assert!(series.needs_review());
        let points = [(0, 50.), (2, 100.), (4, 50.), (6, 100.), (8, 50.)];
        let gapped = located_spread(&points, false).unwrap();
        assert_eq!(gapped.adjacent_ratio, None);
        assert_eq!(gapped.separation, None);
    }

    #[test]
    fn late_observations_keep_direction_and_cancelled_load_warnings() {
        use darcbench_protocol::metrics::Warning;
        let mut b = cycle_fixture(2);
        let mut prototypes = b.modules[..2].to_vec();
        for module in &mut prototypes {
            module.metrics.truncate(1);
            module.warnings.clear();
            series(&mut module.metrics[0], &[100.; 5]);
        }
        b.modules.clear();
        for cycle in 0..3 {
            for (i, mut module) in prototypes.iter().cloned().enumerate() {
                module.cycle = cycle;
                if cycle == 2 && i == 0 {
                    series(&mut module.metrics[0], &[40.; 5]);
                }
                if cycle == 2 && i == 1 {
                    module.status = ModuleStatus::Cancelled;
                    module.metrics.clear();
                    module.warnings.push(Warning {
                        code: WarningCode::ExternalLoad,
                        metric_key: None,
                        message: String::new(),
                    });
                }
                b.modules.push(module);
            }
        }
        let unmodified = b.modules.clone();
        let d = performance_diagnostics(&b);
        assert_eq!(b.modules, unmodified);
        assert_eq!(d.retention_cycles, Some(2));
        assert_eq!(d.cycles.len(), 3);
        let partial = &d.cycles[2];
        let cancelled = prototypes[1].module.id.as_str();
        assert!(!partial.complete_for_retention);
        assert_eq!(partial.missing_modules, [cancelled]);
        assert_eq!(partial.cancelled_modules, [cancelled]);
        assert_eq!(partial.external_load_modules, [cancelled]);
        assert_eq!(d.metrics[0].retention, Some(1.0));
        assert_eq!(d.metrics[0].after_scored_cycle, Some((2, 0.4)));
        assert_eq!(d.metrics[1].after_scored_cycle, None);
        // Turning the same raw observations into latency reverses the comparison.
        for module in b.modules.iter_mut().step_by(2) {
            module.metrics[0].direction = Direction::LowerIsBetter;
            module.metrics[0].key = "custom_latency".into();
        }
        let d = performance_diagnostics(&b);
        assert_eq!(d.metrics[0].after_scored_cycle, Some((2, 2.5)));
        b.modules[4].module.version = "incompatible".into();
        let d = performance_diagnostics(&b);
        assert!(!d.metrics[0].consistent_series);
        assert_eq!(d.metrics[0].observations, 3);
        assert!(d.metrics[0].after_scored_cycle.is_none());
        assert!(d.metrics[0].retention.is_none());
    }

    #[test]
    fn plan_coverage_differs_from_the_observed_basket() {
        let mut b: Bundle = serde_json::from_str(CORPUS[0]).unwrap();
        b.run.profile = Profile::Endurance;
        b.run.modules.truncate(2);
        b.modules.truncate(2);
        b.modules[1].status = ModuleStatus::Failed;
        b.modules[1].metrics.clear();
        let failed = b.modules[1].module.id.as_str();
        b.telemetry.cycle_windows = vec![
            CycleWindow {
                cycle: 0,
                start: 0,
                end: 3,
            },
            CycleWindow {
                cycle: 1,
                start: 3,
                end: 3,
            },
        ];
        let d = performance_diagnostics(&b);
        assert_eq!(d.observed_cycles, 2);
        assert!(d.cycles[0].complete_for_retention);
        assert_eq!(d.cycles[0].failed_modules, [failed]);
        assert_eq!(d.cycles[0].missing_modules, [failed]);
        assert!(!d.cycles[1].complete_for_retention);
        assert_eq!(d.cycles[1].missing_modules.len(), 2);
        assert!(d.retention_cycles.is_none());
    }

    fn cycled_telemetry(n: u32) -> (Vec<ModuleResult>, Vec<TelemetrySnapshot>, Vec<CycleWindow>) {
        let mut template = fixture().modules.remove(0);
        template.metrics.truncate(1);
        let mut modules = Vec::new();
        let mut ticks = Vec::new();
        let mut ranges = Vec::new();
        for cycle in 0..n {
            template.cycle = cycle;
            modules.push(template.clone());
            let start = ticks.len();
            ticks.extend(vec![
                TelemetrySnapshot {
                    cpu_temp_c: Some(40.0),
                    cpu_freq_mhz: Some(3000.0),
                    cpu_steal_pct: 1.0,
                    ..Default::default()
                };
                4
            ]);
            ranges.push(CycleWindow {
                cycle,
                start,
                end: ticks.len(),
            });
        }
        (modules, ticks, ranges)
    }

    #[test]
    fn a_hot_cancelled_tail_does_not_explain_retention_for_earlier_cycles() {
        let (mut modules, mut ticks, mut ranges) = cycled_telemetry(4);
        modules[3].status = ModuleStatus::Cancelled;
        modules[3].metrics.clear();
        let score = sustained::analyse(&modules);
        // The first interval attributed to cycle 2 starts in the previous cycle.
        ticks[8].cpu_steal_pct = 99.0;
        ticks.extend(vec![ticks[12].clone(); 8]);
        ranges[3].end = ticks.len();
        for tick in &mut ticks[12..] {
            tick.cpu_temp_c = Some(90.);
            tick.cpu_freq_mhz = Some(500.);
            tick.cpu_steal_pct = 60.;
        }
        ticks[12].cgroup_cpu = Some(darcbench_protocol::events::CgroupCpuInterval {
            elapsed_usec: 1_000_000,
            usage_usec: 500_000,
            periods: Some(10),
            throttled_periods: Some(1),
            throttled_usec: None,
        });
        let previous = crate::diagnose(Some(1.), false, &ticks).unwrap();
        assert!(previous
            .evidence
            .signals
            .contains(&SustainedSignal::TemperatureRose));
        let d = diagnose_cycles(score.as_ref(), &modules, &ticks, &ranges).unwrap();
        assert_eq!(d.evidence.samples, 24);
        assert_eq!(d.evidence.frequency_drop, Some(0.));
        assert_eq!(d.evidence.temperature_rise_c, Some(0.));
        assert_eq!(d.evidence.steal_pct_closing, 1.);
        assert_eq!(
            d.evidence.signals,
            [
                SustainedSignal::StealVariable,
                SustainedSignal::CgroupThrottled
            ]
        );
        assert!(d.explanation.contains("complete cycles 0 and 2"));
        assert!(d.explanation.contains("Later partial cycles"));
    }

    #[test]
    fn missing_cycle_readings_and_invalid_coordinates_do_not_imply_stability() {
        let (modules, mut ticks, mut ranges) = cycled_telemetry(6);
        let score = sustained::analyse(&modules);
        for tick in &mut ticks[20..] {
            tick.cpu_freq_mhz = None;
            tick.cpu_unavailable = true;
        }
        ticks[20].cpu_temp_c = Some(80.);
        let d = diagnose_cycles(score.as_ref(), &modules, &ticks, &ranges).unwrap();
        // An absolute value is eligible even at a boundary.
        assert_eq!(d.evidence.temperature_rise_c, Some(5.));
        assert_eq!(d.evidence.frequency_drop, None);
        assert_eq!(d.evidence.steal_windows_available, Some(false));
        let absent = diagnose_cycles(score.as_ref(), &modules, &ticks, &ranges[..5]).unwrap();
        assert!(absent.evidence.temperature_rise_c.is_none());
        assert!(absent.explanation.contains("lacks telemetry"));
        ranges[4].end = 21;
        let overlap = diagnose_cycles(score.as_ref(), &modules, &ticks, &ranges).unwrap();
        assert!(overlap.evidence.temperature_rise_c.is_none());
        assert!(overlap.explanation.contains("inconsistent cycle"));
        ranges[4].end = usize::MAX;
        let invalid = diagnose_cycles(score.as_ref(), &modules, &ticks, &ranges).unwrap();
        assert!(!invalid
            .evidence
            .signals
            .contains(&SustainedSignal::TemperatureRose));
    }

    #[test]
    fn the_source_model_controls_category_membership() {
        let mut b: Bundle = serde_json::from_str(CORPUS[0]).unwrap();
        let network_count = |bundle: &Bundle| {
            performance_diagnostics(bundle)
                .categories
                .into_iter()
                .find(|c| c.category == CategoryKey::Network)
                .unwrap()
                .metric_count
        };
        assert_eq!(network_count(&b), 7);
        b.scores.scoring_model = "dbs/0.2.0-dev".into();
        assert_eq!(network_count(&b), 2);
    }

    #[test]
    fn the_html_identifies_repeated_switches_and_escapes_metric_keys() {
        let mut b = fixture();
        b.modules[0].metrics.truncate(1);
        let m = &mut b.modules[0].metrics[0];
        m.key = "<script>untrusted()</script>".into();
        series(m, &[100., 50., 100., 50., 100.]);
        let html = crate::html::render(&b);
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;untrusted()"));
        assert!(html.contains("Separated bands, repeated switches"));
        assert!(html.contains("uncalibrated thresholds"));
    }

    #[test]
    fn all_historical_runs_keep_their_order_digest_score_and_signature() {
        let mut samples = 0;
        let mut summaries = 0;
        let counts = [
            (40, 2, 0),
            (31, 0, 0),
            (40, 0, 0),
            (31, 0, 0),
            (40, 4, 1),
            (31, 0, 0),
        ];
        for (json, expected) in CORPUS.into_iter().zip(counts) {
            let b: Bundle = serde_json::from_str(json).unwrap();
            let digest = b.digest().unwrap();
            let d = performance_diagnostics(&b);
            assert!(!d.across_cycles && d.retention_cycles.is_none());
            assert_eq!(
                d.metrics.len(),
                b.modules.iter().map(|m| m.metrics.len()).sum::<usize>()
            );
            for m in &d.metrics {
                samples += usize::from(m.usable_samples != 0);
                summaries += m.summary_only_series;
                if m.summary_only_series > 0 {
                    assert!(m.retention.is_none() && m.spread.is_none());
                }
            }
            let compared = d.metrics.iter().filter(|m| m.retention.is_some()).count();
            let spreads: Vec<_> = d.metrics.iter().filter_map(|m| m.spread.as_ref()).collect();
            let signals = spreads.iter().filter(|s| s.needs_review()).count();
            let bands = spreads.iter().filter(|s| s.separation.is_some()).count();
            assert_eq!((compared, signals, bands), expected);
            assert!(serde_json::to_value(d).is_ok());
            let html = crate::html::render(&b);
            assert!(html.contains("Performance over time"));
            assert!(html.contains("Short-run retention"));
            assert_eq!(b.digest().unwrap(), digest);
            let verified = crate::verify_offline(&b);
            assert_eq!(verified.signature_valid, Some(true));
            assert_eq!(verified.recomputation_matched, Some(true));
        }
        assert_eq!((samples, summaries), (213, 27));
    }
}
