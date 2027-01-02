//! Reconstruct memory work from the signed plan and check the cache facts
//! against the inventory. Constants describe the v3 and v4 producers independently
//! of the verifier's own machine, page size and cache hierarchy.

use darcbench_inventory::Inventory;
use darcbench_protocol::{metrics::WarningCode, Direction, ModuleResult, Profile};
use serde::Deserialize;
use serde_json::Value;

use super::{
    close_positive,
    kernel_stream::{BANDWIDTH, GRANULE, MAX_BATCH, MAX_BYTES, STEPS},
    InconsistentMetric, KernelContract,
};

mod domains;
mod reservation;
pub(crate) use reservation::check_reservation;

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
    budget_bytes: Option<u64>,
    evidence_reserve_bytes: Option<u64>,
    memory_budget_fraction: f64,
    first_touch: &'a str,
}

impl Plan<'_> {
    /// Recover both buffer sizes from the signed allocation budget. Use
    /// integer division in the same units as the signed byte counts.
    fn check_sizing(
        &self,
        threads: u64,
        inventory: Option<&Inventory>,
        workload: Profile,
        contract: KernelContract,
    ) -> Result<(), &'static str> {
        let budget = self.budget_bytes.ok_or(PLAN)?;
        let evidence = if contract == KernelContract::EvidenceReserve {
            Some(self.evidence_reserve_bytes.filter(|v| *v > 0).ok_or(PLAN)?)
        } else {
            None
        };
        if budget < self.peak_alloc_bytes {
            return Err(PLAN);
        }
        if let Some(inv) = inventory {
            let available = inv
                .platform
                .effective_available_memory(inv.memory.checked_available_bytes());
            let reserve = match evidence {
                Some(bytes) => (available / 16).max(bytes),
                None => (available / 16).min(32 << 20),
            };
            let ceiling = available.saturating_sub(reserve) / 4;
            // Only v3 Endurance lacks the forecast needed for exact replay.
            let exact = evidence.is_some() || workload != Profile::Endurance;
            if budget > ceiling || (exact && budget != ceiling) {
                return Err(PLAN);
            }
        }
        let shared = self.llc_bytes.saturating_mul(4);
        let size = |target: u64, workers: u64| {
            let affordable = budget / 3 / workers;
            target.min(MAX_BYTES).min(affordable).max(GRANULE) / GRANULE * GRANULE
        };
        let single = size(shared.max(32 << 20), 1);
        let multi = if threads == 1 {
            single
        } else {
            size(
                (shared / threads).max(self.l2_bytes.saturating_mul(4)),
                threads,
            )
        };
        if self.single_bytes != single || self.multi_bytes_per_thread != multi {
            return Err(PLAN);
        }
        Ok(())
    }

    fn verify(
        &self,
        m: &ModuleResult,
        contract: KernelContract,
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
                .filter(|w| {
                    w.metric_key.is_none()
                        && w.code == code
                        && (!contract.domains() || !domains::domain_warning(&w.message))
                })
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
    workload: Profile,
) -> Result<(), InconsistentMetric> {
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
    let contract = KernelContract::of(&module.module).ok_or_else(|| mismatch("module.version"))?;
    plan.verify(module, contract, threads, inventory)
        .map_err(mismatch)?;
    if contract.fixed() {
        plan.check_sizing(threads, inventory, workload, contract)
            .map_err(mismatch)?;
    }
    if contract.domains() {
        domains::check(module, &plan, threads, inventory).map_err(mismatch)?;
    }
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
        if access == "cache_read" {
            bytes = cache;
        }
        let streams = if latency {
            1
        } else {
            BANDWIDTH
                .into_iter()
                .find(|&(name, _)| name == access)
                .ok_or_else(|| mismatch("key"))?
                .1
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
            .filter(|n| (1..=MAX_BATCH).contains(n))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};

    #[test]
    fn v4_uses_the_larger_evidence_reserve_even_for_a_single_quick_pass(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut b = quick_bundle(fixture("memory.bandwidth"));
        let available = 39_329_792;
        b.environment.platform.cgroup_mem_limit_bytes = Some(40 << 20);
        b.environment.platform.cgroup_mem_available_bytes = Some(available).into();
        let mut plan = Plan::deserialize(&b.modules[0].context["plan"])?;
        // Reproduce the two-worker buffer sizes at the observed headroom.
        plan.budget_bytes = Some(9_086_976);
        plan.single_bytes = 3_026_944;
        plan.multi_bytes_per_thread = 1_511_424;
        plan.multi_bytes_aggregate = 3_022_848;
        plan.peak_alloc_bytes = 9_080_832;
        let check = |p: &Plan<'_>| {
            p.check_sizing(
                2,
                Some(&b.environment),
                Profile::Quick,
                KernelContract::EvidenceReserve,
            )
        };
        check(&plan)?;
        plan.budget_bytes = Some((available - available / 16) / 4);
        if check(&plan).is_ok() {
            return Err("accepted a budget that ignores the evidence reserve".into());
        }
        plan.budget_bytes = Some(9_086_976);
        plan.evidence_reserve_bytes = None;
        if check(&plan).is_ok() {
            return Err("accepted a missing evidence reserve".into());
        }
        Ok(())
    }
}
