//! Independently recover the v4 agent's resident evidence allowance.
//! The module list is frozen before preflight, even if a later attempt
//! never starts. Changing the producer forecast requires a new contract.

use super::{InconsistentMetric, KernelContract};
use crate::Bundle;
use darcbench_protocol::{events::PreflightCompleted, metrics::ModuleStatus, Profile};

#[derive(Default)]
struct Forecast {
    seconds: u64,
    stream_kib: u64,
    results_kib: u64,
    slots: u64,
    storage: bool,
    other_scratch_bytes: u64,
}

impl Forecast {
    fn for_plan(bundle: &Bundle) -> Option<Self> {
        let run = &bundle.run;
        if run.modules.is_empty() || run.modules.len() > 11 {
            return None;
        }
        let (column, adaptive, regular) = match run.workload_profile? {
            Profile::Standard => (1, 16, 9),
            Profile::Deep => (2, 25, 14),
            Profile::WebOnly => (3, 9, 9),
            _ => (0, 6, 6),
        };
        let mut plan = Self::default();
        // Frozen per-pass estimates in Quick, Standard, Deep and WebOnly
        // order. Endurance and Custom use Quick parameters. The storage
        // estimate excludes its 1..=4 seconds of initial fixture writes.
        for m in &run.modules {
            let (times, reps, costs) = match (m.id.as_str(), m.version.as_str()) {
                ("cpu.mixed", _) if KernelContract::of(m) == Some(KernelContract::CpuDispatch) => {
                    ([16, 54, 135, 33], adaptive, [40, 48, 80])
                }
                ("memory.bandwidth", _)
                    if KernelContract::of(m) == Some(KernelContract::EvidenceReserve) =>
                {
                    ([34, 84, 189, 56], adaptive, [62, 74, 113])
                }
                ("storage.mixed", "3.1.3" | "4.0.0") => {
                    plan.storage = true;
                    ([13, 27, 64, 27], regular, [72, 40, 96])
                }
                ("network.transfer", "4.0.0" | "4.0.1") => {
                    ([122, 183, 262, 183], regular, [96, 64, 128])
                }
                ("web.static", "2.1.1" | "2.1.2" | "2.2.0") => {
                    ([21, 29, 69, 29], regular, [96, 64, 128])
                }
                ("php.runtime", "2.0.1" | "2.0.2") => ([44, 65, 113, 65], regular, [96, 64, 128]),
                ("node.runtime", "3.0.1" | "4.0.0" | "4.0.1") => {
                    ([39, 60, 107, 60], regular, [96, 64, 128])
                }
                ("database.cache", "2.2.0") => ([100; 4], 6, [96, 64, 128]),
                ("database.oltp", "2.1.0") => ([200; 4], 6, [640, 640, 128]),
                ("deployment.container", "3.1.0") => ([200; 4], 6, [96, 64, 128]),
                ("wordpress.site", "2.0.1") => ([360; 4], 6, [96, 64, 128]),
                _ => return None,
            };
            let scaled = |value: u64| (value * reps).div_ceil(6);
            plan.seconds += times[column];
            plan.stream_kib += scaled(costs[0]);
            plan.results_kib += scaled(costs[1]);
            plan.slots += scaled(costs[2]);
            // The signed footprint sums the fixture and these fixed
            // manifest allowances once, even for a repeated plan.
            plan.other_scratch_bytes += match m.id.as_str() {
                "php.runtime" => 64 << 10,
                "node.runtime" => 1 << 20,
                "deployment.container" => 176 << 20,
                "wordpress.site" => 350 << 20,
                _ => 0,
            };
        }
        Some(plan)
    }

    fn matches(&self, bundle: &Bundle, bytes: u64, preflight: Option<&PreflightCompleted>) -> bool {
        let mut fixture = bundle
            .modules
            .iter()
            .find(|m| {
                m.module.id.as_str() == "storage.mixed"
                    && matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
            })
            .and_then(|m| m.context.get("plan")?.get("fixture_bytes")?.as_u64());
        if let Some(p) = preflight.filter(|_| self.storage) {
            let Some(size) = p
                .estimated_bytes_written
                .checked_sub(self.other_scratch_bytes)
            else {
                return false;
            };
            if !crate::evidence::valid_storage_fixture(size) || fixture.is_some_and(|n| n != size) {
                return false;
            }
            fixture = Some(size);
        }
        let mut fill = match (self.storage, fixture) {
            (false, _) => 0..=0,
            (true, Some(size)) => {
                let seconds = (size >> 20).div_ceil(600);
                if !(1..=4).contains(&seconds) {
                    return false;
                }
                seconds..=seconds
            }
            // A bundle without the event log can end before storage and
            // lack both the fixture and the aggregate preflight footprint.
            (true, None) => 1..=4,
        };
        let target = bundle.run.cycle_target_minutes.map(|m| u64::from(m) * 60);
        fill.any(|extra| {
            let pass = self.seconds + extra;
            let count = target.map_or(1, |seconds| (seconds / pass).max(2));
            let duration = pass * count;
            let ticks = duration.max(target.unwrap_or_default()) + 1;
            let resident = (count * self.slots + ticks + ticks.div_ceil(10)).min(4096);
            // Two copies of the stream and four of the results, 2 KiB
            // per retained envelope, 4 KiB per tick, 2 MiB fixed.
            let kib = 2048
                + (2 * self.stream_kib + 4 * self.results_kib) * count
                + 2 * resident
                + 4 * ticks;
            bytes == kib * 1024 && preflight.is_none_or(|p| p.estimated_duration_s == duration)
        })
    }
}

pub(crate) fn check_reservation(
    bundle: &Bundle,
    preflight: Option<&PreflightCompleted>,
) -> Result<(), InconsistentMetric> {
    let mut frozen = None;
    for (module_index, m) in bundle.modules.iter().enumerate() {
        if m.module.id.as_str() != "memory.bandwidth"
            || KernelContract::of(&m.module) != Some(KernelContract::EvidenceReserve)
            || !matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
        {
            continue;
        }
        let mismatch = InconsistentMetric {
            module_index,
            metric_index: 0,
            field: "context.plan.evidence_reserve_bytes",
        };
        let Some(plan) = m.context.get("plan") else {
            return Err(mismatch);
        };
        let Some(bytes) = plan.get("evidence_reserve_bytes").and_then(|v| v.as_u64()) else {
            return Err(mismatch);
        };
        if let Some(previous) = frozen {
            if previous != bytes {
                return Err(mismatch);
            }
        } else {
            if !Forecast::for_plan(bundle).is_some_and(|f| f.matches(bundle, bytes, preflight)) {
                return Err(mismatch);
            }
            frozen = Some(bytes);
        }
        if let Some(p) = preflight {
            let peak = plan.get("peak_alloc_bytes").and_then(|v| v.as_u64());
            if peak
                .and_then(|n| n.checked_add(bytes))
                .is_none_or(|total| total > p.estimated_peak_memory_bytes)
            {
                return Err(mismatch);
            }
        }
    }
    Ok(())
}
