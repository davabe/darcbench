//! Reconstruct memory work from the signed plan and check the cache facts
//! against the inventory. Constants describe the v3 producer independently
//! of the verifier's own machine, page size and cache hierarchy.

use darcbench_inventory::Inventory;
use darcbench_protocol::{metrics::WarningCode, Direction, ModuleResult};
use serde::Deserialize;
use serde_json::Value;

use super::{close_positive, InconsistentMetric};

const GRANULE: u64 = 4096;
const MAX_BYTES: u64 = 512 << 20;
const DEFAULT_LLC: u64 = 32 << 20;
const DEFAULT_L2: u64 = 256 << 10;
const PLAN: &str = "context.plan";

#[derive(Deserialize)]
struct Plan<'a> {
    single_bytes: u64,
    multi_bytes_per_thread: u64,
    multi_bytes_aggregate: u64,
    cache_bytes: u64,
    llc_bytes: u64,
    l2_bytes: u64,
    llc_assumed: bool,
    l2_assumed: bool,
    llc_multiple: u64,
    l2_multiple: u64,
    single_contaminated: bool,
    multi_contaminated: bool,
    peak_alloc_bytes: u64,
    memory_budget_fraction: f64,
    first_touch: &'a str,
}

impl Plan<'_> {
    fn verify(
        &self,
        m: &ModuleResult,
        threads: u64,
        inventory: Option<&Inventory>,
    ) -> Result<(), &'static str> {
        let single = self.single_bytes;
        let multi = self.multi_bytes_per_thread;
        let aggregate = multi.checked_mul(threads).ok_or(PLAN)?;
        let peak = single.max(aggregate).checked_mul(3).ok_or(PLAN)?;
        let valid = |n: u64| (GRANULE..=MAX_BYTES).contains(&n) && n.is_multiple_of(GRANULE);
        if !valid(single)
            || !valid(multi)
            || (threads == 1 && single != multi)
            || self.first_touch != "single_coordinator_multi_parallel_unpinned_workers"
            || self.multi_bytes_aggregate != aggregate
            || self.peak_alloc_bytes != peak
            || self.memory_budget_fraction != 0.25
            || self.llc_multiple != 4
            || self.l2_multiple != 4
            || self.llc_bytes == 0
            || self.l2_bytes == 0
            || (self.llc_assumed && self.llc_bytes != DEFAULT_LLC)
            || (self.l2_assumed && self.l2_bytes != DEFAULT_L2)
        {
            return Err(PLAN);
        }
        let cache = (self.l2_bytes / 2).clamp(GRANULE, single.min(multi)) / GRANULE * GRANULE;
        let shared_min = self.llc_bytes.saturating_mul(2);
        let private_min = self.l2_bytes.saturating_mul(2);
        let single_small = single < shared_min.max(private_min);
        let multi_small = aggregate < shared_min || multi < private_min;
        if self.cache_bytes != cache
            || self.single_contaminated != single_small
            || self.multi_contaminated != multi_small
        {
            return Err(PLAN);
        }
        // One warning per affected shape. A sample-specific validation
        // warning cannot acknowledge an unknown cache topology.
        let warnings = |code| {
            m.warnings
                .iter()
                .filter(|w| w.metric_key.is_none() && w.code == code)
                .count()
        };
        if ((self.l2_assumed || self.llc_assumed) && warnings(WarningCode::ValidationFailed) == 0)
            || warnings(WarningCode::MemoryPressure)
                < usize::from(single_small) + usize::from(multi_small)
        {
            return Err("warnings");
        }
        if let Some(inv) = inventory {
            self.bind(m, inv)?;
        }
        Ok(())
    }

    fn bind(&self, m: &ModuleResult, inv: &Inventory) -> Result<(), &'static str> {
        let caches = &inv.cpu.caches;
        let llc = caches
            .iter()
            .map(|c| c.size_bytes)
            .max()
            .filter(|n| *n != 0);
        let l2 = caches
            .iter()
            .find(|c| c.level == "L2")
            .map(|c| c.size_bytes)
            .filter(|n| *n != 0);
        if self.llc_assumed != llc.is_none()
            || self.l2_assumed != l2.is_none()
            || self.llc_bytes != llc.unwrap_or(DEFAULT_LLC)
            || self.l2_bytes != l2.unwrap_or(DEFAULT_L2)
        {
            return Err(PLAN);
        }
        if m.context.get("numa_nodes") != Some(&serde_json::json!(inv.cpu.numa_nodes)) {
            return Err("context.numa_nodes");
        }
        Ok(())
    }
}

/// Reconstruct logical memory traffic, including both directions of copy
/// and all three streams of triad. A dependent load reports time per step.
pub(super) fn check(
    module: &ModuleResult,
    module_index: usize,
    inventory: Option<&Inventory>,
) -> Result<(), InconsistentMetric> {
    const STEPS: u64 = 1 << 16;
    const SEED: u64 = 0x0DA2_C8E0_C4A1_5EED;
    let mismatch = |field| InconsistentMetric {
        module_index,
        metric_index: 0,
        field,
    };
    let context = &module.context;
    if context.get("workload_version").and_then(Value::as_str)
        != Some(module.module.version.as_str())
    {
        return Err(mismatch("context.workload_version"));
    }
    if context.get("seed").and_then(Value::as_str) != Some(SEED.to_string().as_str())
        || context.get("worker_seed_step").and_then(Value::as_u64) != Some(0x9E37_79B9)
    {
        return Err(mismatch("context.seed"));
    }
    if context.get("timing").and_then(Value::as_str)
        != Some("earliest_worker_start_to_latest_worker_end")
    {
        return Err(mismatch("context.timing"));
    }
    if context
        .get("latency_steps_per_pass")
        .and_then(Value::as_u64)
        != Some(STEPS)
    {
        return Err(mismatch("context.latency_steps_per_pass"));
    }
    let threads = context
        .get("threads")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| mismatch("context.threads"))?;
    let plan = context
        .get("plan")
        .and_then(|p| Plan::deserialize(p).ok())
        .ok_or_else(|| mismatch(PLAN))?;
    plan.verify(module, threads, inventory).map_err(mismatch)?;
    let single = plan.single_bytes;
    let multi = plan.multi_bytes_per_thread;
    let cache = plan.cache_bytes;
    let calibration = context
        .get("calibration")
        .and_then(Value::as_object)
        .filter(|v| v.len() == 13)
        .ok_or_else(|| mismatch("context.calibration"))?;
    if module.metrics.len() != 13 {
        return Err(mismatch("metrics"));
    }
    for (metric_index, metric) in module.metrics.iter().enumerate() {
        let mismatch = |field| InconsistentMetric {
            module_index,
            metric_index,
            field,
        };
        let (access, shape) = metric.key.split_once('.').ok_or_else(|| mismatch("key"))?;
        let latency = access == "latency_random";
        let (workers, mut bytes) = match shape {
            "single" => (1, single),
            "multi" if !latency => (threads, multi),
            _ => return Err(mismatch("key")),
        };
        let streams = match access {
            "sequential_read" | "sequential_write" | "random_read" | "latency_random" => 1,
            "sequential_copy" => 2,
            "triad" => 3,
            "cache_read" => {
                bytes = cache;
                1
            }
            _ => return Err(mismatch("key")),
        };
        let (unit, direction) = if latency {
            ("ns", Direction::LowerIsBetter)
        } else {
            ("MiB/s", Direction::HigherIsBetter)
        };
        if metric.unit != unit {
            return Err(mismatch("unit"));
        }
        if metric.direction != direction || metric.measures_dispersion || metric.tail_quantile {
            return Err(mismatch("direction"));
        }
        let passes = calibration
            .get(&format!("{}.passes", metric.key))
            .and_then(Value::as_u64)
            .filter(|n| (1..=1 << 24).contains(n))
            .ok_or_else(|| mismatch("context.calibration"))?;
        let mib = bytes as f64 / 1_048_576.0 * workers as f64 * streams as f64 * passes as f64;
        for sample in &metric.samples {
            let expected = if latency {
                sample.duration_ms * 1e6 / (STEPS * passes) as f64
            } else {
                mib * 1000.0 / sample.duration_ms
            };
            if sample.duration_ms <= 0.0 || !close_positive(sample.value, expected) {
                return Err(mismatch("samples"));
            }
        }
    }
    let cached = module
        .metric("cache_read.single")
        .ok_or_else(|| mismatch("metrics"))?;
    let stream = module
        .metric("sequential_read.single")
        .ok_or_else(|| mismatch("metrics"))?;
    if !context
        .get("cache_cliff")
        .and_then(Value::as_f64)
        .is_some_and(|ratio| close_positive(ratio, cached.value / stream.value))
    {
        return Err(mismatch("context.cache_cliff"));
    }
    Ok(())
}
