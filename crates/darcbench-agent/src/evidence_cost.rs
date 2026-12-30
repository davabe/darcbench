//! Resource planning for single-pass and repeated local measurements.
//!
//! Work buffers are reused. Evidence survives every pass until the agent
//! commits the signed bundle, event log and report. Size allowances are
//! rounded up from offline replay, not bounds on arbitrary input strings.
//! See docs/experiments/2026-12-15-endurance-memory.md.

use crate::runner::{MIN_ENDURANCE_CYCLES, REPLAY_BUFFER};
use darcbench_inventory::storage::{StorageInfo, WriteCapacity};
use darcbench_modules::module::RepetitionPolicy;
use darcbench_modules::{
    cpu_mixed, database_oltp, memory_bandwidth, storage_mixed, ModuleParams, Registry,
};
use darcbench_protocol::ModuleId;
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;

/// Keep the extra space actionable even at a one-byte boundary. Rounding
/// each operand first would overstate the deficit by up to a whole MiB.
pub(crate) fn space_detail(free: Option<u64>, required: u128) -> String {
    let mib = u128::from(MIB);
    let need = required.div_ceil(mib);
    match free {
        Some(free) => {
            let extra = required.saturating_sub(u128::from(free)).div_ceil(mib);
            format!(
                "Required {need} MiB, available {} whole MiB. Free {extra} MiB more. \
                 Required and additional space are rounded up.",
                free / MIB
            )
        }
        None => format!("Required {need} MiB (rounded up). Free space could not be determined."),
    }
}

/// Only explanations generated from local capacity counters can enter the
/// signed failure record. Operating-system errors may contain private paths.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct CommitSpace(String);

pub(crate) fn pass_count(target: Duration, seconds: u64) -> u64 {
    target
        .as_secs()
        .checked_div(seconds)
        .unwrap_or_default()
        .max(u64::from(MIN_ENDURANCE_CYCLES))
}

#[derive(Clone, Copy, Default)]
pub(crate) struct EvidencePlan {
    pub(crate) pass_seconds: u64,
    working_bytes: u64,
    memory_workload_bytes: u64,
    stream_kib: u64,
    compact_kib: u64,
    events: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EvidenceCost {
    stream: u64,
    pub(crate) memory: u64,
    pub(crate) output: u64,
    pub(crate) compact_json: u64,
    pub(crate) local_json: u64,
}

/// The results, state and scratch directories may live on separate mounts.
/// On a RAM filesystem the output coexists with the in-process evidence.
#[derive(Clone, Copy)]
pub(crate) struct ResultsSpace {
    pub(crate) free: Option<u64>,
    /// After accounting for any missing components of the runs directory.
    pub(crate) inodes: Option<u64>,
    pub(crate) memory_backed: bool,
}

impl ResultsSpace {
    pub(crate) fn at(runs: &std::path::Path) -> Self {
        let ancestor = StorageInfo::existing_directory_or_ancestor(runs);
        let capacity = ancestor.and_then(WriteCapacity::at).unwrap_or_default();
        let missing = ancestor
            .and_then(|dir| runs.strip_prefix(dir).ok())
            .map_or(0, |suffix| suffix.components().count() as u64);
        Self {
            free: capacity.bytes,
            inodes: capacity.inodes.map(|n| n.saturating_sub(missing)),
            memory_backed: StorageInfo::memory_backed_for_or_ancestor(runs).unwrap_or(true),
        }
    }

    pub(crate) fn check_inodes(self) -> Result<(), CommitSpace> {
        // The staging directory becomes the final directory by rename.
        // The three regular files each need their own inode.
        if let Some(n) = self.inodes.filter(|n| *n < 4) {
            return Err(CommitSpace(format!(
                "The results filesystem needs 4 free inodes for one run directory and three files. \
                 After allowing for missing parents, {n} available. Check free inodes with df -i."
            )));
        }
        Ok(())
    }

    fn resident_bytes(self, output: u64) -> u64 {
        if self.memory_backed {
            output
        } else {
            0
        }
    }

    /// Recheck the actual output at commit, including after a cancellation.
    /// The headroom check occurs while the HTML and event log are resident.
    pub(crate) fn check_commit(
        self,
        pretty: u64,
        html: u64,
        events: u64,
        live_memory: u64,
    ) -> Result<(), CommitSpace> {
        self.check_inodes()?;
        // Keep an allowance for terminal events, metadata and small buffers.
        let output = pretty
            .saturating_add(html)
            .saturating_add(events)
            .saturating_add(MIB);
        let required = u128::from(crate::preflight::MIN_FREE_BYTES) + u128::from(output);
        if self.free.is_none_or(|free| u128::from(free) < required) {
            return Err(CommitSpace(format!(
                "Results filesystem including the 2 GiB reserve. {}",
                space_detail(self.free, required)
            )));
        }
        let budget = live_memory as f64 * darcbench_modules::MEMORY_BLOCK_SHARE;
        if self.resident_bytes(output) as f64 > budget {
            return Err(CommitSpace(format!(
                "The results filesystem is treated as memory-backed. Writing the evidence \
                 requires {} MiB (rounded up). The live memory budget allows {} whole MiB.",
                output.div_ceil(MIB),
                budget as u64 / MIB
            )));
        }
        Ok(())
    }
}

/// Observed stream size and extra working space deferred until finalisation.
#[derive(Clone, Copy, Default)]
pub(crate) struct Retained {
    pub(crate) logged: u64,
    pub(crate) restore_bytes: u64,
}

impl EvidencePlan {
    pub(crate) fn new(ids: &[ModuleId], registry: &Registry, params: &ModuleParams) -> Self {
        let mut plan = Self::default();
        for id in ids {
            let mut repetitions = 6;
            if let Some(module) = registry.get(id) {
                plan.pass_seconds = plan
                    .pass_seconds
                    .saturating_add(module.estimated_duration_s(params));
                let bytes = module.estimated_peak_memory_bytes(params);
                plan.working_bytes = plan.working_bytes.max(bytes);
                if id.as_str() == memory_bandwidth::MODULE_ID {
                    plan.memory_workload_bytes = bytes;
                }
                repetitions = match module.manifest().repetition_policy {
                    RepetitionPolicy::Fixed => 6,
                    RepetitionPolicy::Profiled => {
                        u64::from(params.measured_reps) + u64::from(params.warmup_reps)
                    }
                    RepetitionPolicy::AdaptiveCpuMemory => params.cpu_memory_rep_budget(),
                };
            }
            // KiB for non-telemetry events and compact module results, then
            // event slots. Endurance uses one warm-up and five repetitions.
            let (stream, compact, slots) = match id.as_str() {
                // Each calibration can retain 25 batches of up to three
                // timers. Reserve another 3 KiB per shape, rounded up.
                cpu_mixed::MODULE_ID => (40, 48, 80),
                // Up to 32 cache classes, repeated in the compact comparison
                // record, plus a review and at most one new warning.
                memory_bandwidth::MODULE_ID => (62, 74, 113),
                storage_mixed::MODULE_ID => (72, 40, 96),
                // Two scheduled latency traces of up to 8192 rows each.
                database_oltp::MODULE_ID => (640, 640, 128),
                // Unknown selections fail preflight. Reserve space even in
                // their preview until a new cycling workload has its own rate.
                _ => (96, 64, 128),
            };
            // Scale the whole allowance conservatively above the Quick
            // and Endurance baseline of one warm-up plus five samples.
            let scale = |n: u64| (n * repetitions.max(6)).div_ceil(6);
            plan.stream_kib += scale(stream);
            plan.compact_kib += scale(compact);
            plan.events += scale(slots);
        }
        plan
    }

    pub(crate) fn project(self, target: Duration) -> EvidenceCost {
        let passes = pass_count(target, self.pass_seconds);
        self.cost(
            passes,
            target
                .as_secs()
                .max(passes.saturating_mul(self.pass_seconds)),
        )
    }

    pub(crate) fn for_run(self, target: Option<Duration>) -> EvidenceCost {
        match target {
            Some(duration) => self.project(duration),
            None => self.cost(1, self.pass_seconds),
        }
    }

    /// Estimate at a real cycle boundary. More cycles can fit than originally
    /// projected. Account for the telemetry wall clock independently of work.
    pub(crate) fn cost(self, passes: u64, seconds: u64) -> EvidenceCost {
        let ticks = seconds.saturating_add(1);
        // With process clocks, cgroup deltas and thermal coverage a
        // telemetry envelope can exceed 1 KiB. Include room for heartbeats.
        let stream = self
            .stream_kib
            .saturating_mul(passes)
            .saturating_mul(KIB)
            .saturating_add(ticks.saturating_mul(1536));
        let results = self.compact_kib.saturating_mul(passes).saturating_mul(KIB);
        let slots = self
            .events
            .saturating_mul(passes)
            .saturating_add(ticks)
            .saturating_add(ticks.div_ceil(10))
            .min(REPLAY_BUFFER as u64);
        // Reserve two stream lengths for Vec growth, up to two KiB per
        // resident replay/broadcast entry and one KiB for each raw tick.
        // Four result lengths cover the in-memory results, canonical message
        // and HTML rendering. Allow 2 MiB for inventory and fixed overhead.
        let memory = (2 * MIB)
            .saturating_add(stream.saturating_mul(2))
            .saturating_add(slots * 2 * KIB)
            .saturating_add(ticks.saturating_mul(KIB))
            .saturating_add(results.saturating_mul(4));
        let compact_json = results.saturating_add(256 * KIB);
        let local_json = compact_json.saturating_mul(2);
        let output = stream
            .saturating_add(local_json)
            .saturating_add(compact_json)
            .saturating_add(MIB);
        EvidenceCost {
            stream,
            memory,
            output,
            compact_json,
            local_json,
        }
    }

    /// The work buffers have been released by the time files are written.
    pub(crate) fn peak(self, cost: EvidenceCost, results: ResultsSpace) -> u64 {
        cost.memory
            .saturating_add(self.working_bytes.max(results.resident_bytes(cost.output)))
    }

    /// Reserve for the next pass against both original headroom and live
    /// availability. A live cgroup reading already accounts for prior passes.
    pub(crate) fn check_next(
        self,
        completed: u32,
        elapsed: Duration,
        retained: Retained,
        initial_memory: u64,
        live_memory: u64,
        results: ResultsSpace,
    ) -> Result<(), String> {
        let completed = u64::from(completed);
        let current = self.cost(completed, elapsed.as_secs());
        let mut next = self.cost(
            completed + 1,
            elapsed.as_secs().saturating_add(self.pass_seconds),
        );
        let overflow = retained.logged.saturating_sub(current.stream);
        next.output = next.output.saturating_add(overflow);
        let total = self
            .peak(next, results)
            .saturating_add(overflow.saturating_mul(2));
        let exceeds = |bytes: u64, available: u64| {
            available == 0
                || bytes as f64 > available as f64 * darcbench_modules::MEMORY_BLOCK_SHARE
        };
        if exceeds(total, initial_memory) {
            return Err("Another cycle would exceed the initial memory budget for work and retained evidence.".into());
        }
        // Work and finalisation run sequentially. Keep space for the larger
        // of the two and the additional evidence from this pass.
        let growth = next.memory.saturating_sub(current.memory);
        // Check the smaller RAM-module ceiling before any earlier workload
        // can reserve storage or write a fixture. Recheck it at dispatch too.
        if self.memory_workload_bytes
            > memory_bandwidth::buffer_budget_bytes(live_memory.saturating_sub(growth))
        {
            return Err("Another cycle would exceed the 25% memory workload budget after allowing for evidence growth.".into());
        }
        // Previous phases retained typed batches. Their expanded objects
        // will coexist with the report at commit. Budget for that headroom
        // even though the live reading does not yet include the objects.
        let commit = next
            .local_json
            .saturating_add(retained.restore_bytes)
            .saturating_add(results.resident_bytes(next.output));
        let additional = growth.saturating_add(self.working_bytes.max(commit));
        if exceeds(additional, live_memory) {
            return Err(
                "Insufficient live memory to run another cycle and save the evidence.".into(),
            );
        }
        results.check_inodes().map_err(|e| e.to_string())?;
        let required = u128::from(crate::preflight::MIN_FREE_BYTES) + u128::from(next.output);
        if results
            .free
            .is_none_or(|available| u128::from(available) < required)
        {
            return Err(format!(
                "Cannot confirm space for another cycle and the results filesystem reserve. {}",
                space_detail(results.free, required)
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_frozen_forecasts_match_the_executable_catalogue() -> anyhow::Result<()> {
        let registry = Registry::builtin();
        let cases = include_str!("../../../benchmarks/memory/reservation-v4.csv");
        for line in cases.lines().skip(1) {
            let cols: Vec<_> = line.split(',').collect();
            let n = |i: usize| cols[i].parse::<u64>();
            let mut params = ModuleParams::for_profile(cols[0].parse()?);
            params.facts.free_scratch_bytes = Some(n(1)? * 8 * MIB);
            let ids = cols[6]
                .split_whitespace()
                .map(ModuleId::new)
                .collect::<Result<Vec<_>, _>>()?;
            anyhow::ensure!(registry.validate(&ids).is_ok(), "invalid catalogue: {line}");
            let plan = EvidencePlan::new(&ids, &registry, &params);
            let minutes = n(2)?;
            let target = (minutes != 0).then(|| Duration::from_secs(minutes * 60));
            anyhow::ensure!(plan.pass_seconds == n(3)?, "pass duration: {line}");
            anyhow::ensure!(
                target.map_or(1, |t| pass_count(t, plan.pass_seconds)) == n(4)?,
                "pass count: {line}"
            );
            anyhow::ensure!(plan.for_run(target).memory == n(5)?, "memory cost: {line}");
        }
        Ok(())
    }

    #[test]
    fn projected_cost_covers_the_replay_corpus_and_grows_beyond_the_queue() {
        let registry = Registry::builtin();
        let params = ModuleParams::for_profile(darcbench_protocol::Profile::Endurance);
        let mut ids = registry.modules_for_profile(darcbench_protocol::Profile::Endurance);
        let all = EvidencePlan::new(&ids, &registry, &params);
        ids.retain(|id| id.as_str() == cpu_mixed::MODULE_ID);
        let cpu = EvidencePlan::new(&ids, &registry, &params);
        assert_eq!(cpu.pass_seconds, 16);
        assert_eq!(
            pass_count(Duration::from_secs(86400), cpu.pass_seconds),
            5400
        );
        let cost = cpu.cost(512, 512 * 11);
        assert!(cost.memory > 47 * MIB);
        assert!(cost.local_json >= 9_783_402);
        assert!(cost.output >= 9_783_402 + 20_622_631 + 1_338_843);
        let cost = all.cost(96, 96 * 108);
        assert!(cost.memory > 47 * MIB);
        assert!(cost.local_json >= 7_572_738);
        assert!(cost.output >= 7_572_738 + 18_122_963 + 919_704);
        assert!(all.cost(97, 96 * 108).memory > cost.memory);
        assert!(all.cost(96, 96 * 109).memory > cost.memory);
        assert_eq!(all.cost(u64::MAX, u64::MAX).memory, u64::MAX);
        assert_eq!(all.cost(u64::MAX, u64::MAX).output, u64::MAX);
    }

    #[test]
    fn recheck_initial_budget_live_pressure_actual_stream_and_output_reserve() {
        let plan = EvidencePlan {
            pass_seconds: 16,
            working_bytes: 20 * MIB,
            stream_kib: 40,
            compact_kib: 16,
            events: 80,
            memory_workload_bytes: 0,
        };
        let free = crate::preflight::MIN_FREE_BYTES + plan.cost(3, 48).output;
        let check = |cycles, logged, now, free| {
            let results = ResultsSpace {
                free,
                inodes: None,
                memory_backed: false,
            };
            plan.check_next(
                cycles,
                Duration::from_secs(32),
                Retained {
                    logged,
                    restore_bytes: 0,
                },
                64 * MIB,
                now,
                results,
            )
        };
        assert!(check(2, 0, 40 * MIB, Some(free)).is_ok());
        assert!(check(2, 0, 40 * MIB, Some(free - 1)).is_err());
        assert!(check(2, 0, 40 * MIB, None).is_err());
        assert!(check(2, 0, 30 * MIB, Some(free)).is_err());
        assert!(check(2, 0, 0, Some(free)).is_err());
        // Excess events can consume the original reservation even when
        // memory becomes more plentiful later in the run.
        assert!(check(2, 12 * MIB, 256 * MIB, Some(u64::MAX)).is_err());
        assert!(check(100, 0, 256 * MIB, Some(u64::MAX)).is_err());
        assert!(check(2, 0, 256 * MIB, Some(u64::MAX)).is_ok());
    }

    #[test]
    fn scarce_inodes_stop_both_the_next_cycle_and_final_publication() {
        let plan = EvidencePlan::default();
        for inodes in [None, Some(0), Some(3), Some(4), Some(u64::MAX)] {
            let space = ResultsSpace {
                free: Some(8 << 30),
                inodes,
                memory_backed: false,
            };
            let expected = inodes.is_none_or(|n| n >= 4);
            let next = plan.check_next(
                1,
                Duration::from_secs(60),
                Retained::default(),
                1 << 30,
                1 << 30,
                space,
            );
            assert_eq!(next.is_ok(), expected);
            let commit = space.check_commit(MIB, MIB, MIB, 1 << 30);
            assert_eq!(commit.is_ok(), expected);
            if !expected {
                assert!(next.is_err_and(|s| s.contains("inodes")));
                assert!(commit.is_err_and(|s| s.to_string().contains("inodes")));
            }
        }
    }

    #[test]
    fn capacity_message_rounds_the_actual_deficit_and_never_invents_a_reading() {
        let detail = space_detail(Some(MIB - 1), u128::from(MIB + 1));
        assert!(detail.contains("Required 2 MiB") && detail.contains("available 0 whole MiB"));
        assert!(detail.contains("Free 1 MiB more"));
        let detail = space_detail(None, u128::from(u64::MAX) + 2);
        assert!(
            detail.contains("17592186044417 MiB") && detail.contains("could not be determined")
        );
        assert!(!detail.contains("more"));
    }

    #[test]
    fn final_reserve_includes_files_still_in_memory_and_unexpected_growth() {
        let output = 52 * MIB;
        let free = crate::preflight::MIN_FREE_BYTES + output;
        let disk = ResultsSpace {
            free: Some(free),
            inodes: None,
            memory_backed: false,
        };
        let ram = ResultsSpace {
            memory_backed: true,
            ..disk
        };
        let check = |space: ResultsSpace, live, extra| {
            space.check_commit(10 * MIB, MIB, 40 * MIB + extra, live)
        };
        assert!(check(disk, 34 * MIB, 0).is_ok());
        assert!(check(disk, 34 * MIB, 1).is_err_and(|e| e.to_string().contains("Free 1 MiB more")));
        assert!(check(ram, 34 * MIB, 0)
            .is_err_and(|e| e.to_string().contains("memory budget allows 20 whole MiB")));
        assert!(check(ram, 100 * MIB, 0).is_ok());
        assert!(check(ram, 0, 0).is_err());
        assert!(check(ResultsSpace { free: None, ..disk }, 100 * MIB, 0).is_err());
        assert!(ram.check_commit(u64::MAX, 1, 1, 100 * MIB).is_err());
    }

    #[test]
    fn memory_backed_results_charge_the_whole_stream_at_commit() {
        let plan = EvidencePlan {
            pass_seconds: 16,
            working_bytes: 20 * MIB,
            memory_workload_bytes: 0,
            stream_kib: 40,
            compact_kib: 16,
            events: 80,
        };
        let disk = ResultsSpace {
            free: Some(5 << 30),
            inodes: None,
            memory_backed: false,
        };
        let ram = ResultsSpace {
            memory_backed: true,
            ..disk
        };
        let cost = plan.cost(512, 30_016);
        assert!(cost.output > plan.working_bytes);
        assert_eq!(plan.peak(cost, disk), cost.memory + plan.working_bytes);
        assert_eq!(plan.peak(cost, ram), cost.memory + cost.output);
        let short = plan.project(Duration::from_secs(120));
        assert_eq!(plan.peak(short, ram), plan.peak(short, disk));
        let check = |results, live| {
            plan.check_next(
                511,
                Duration::from_secs(30_000),
                Retained {
                    logged: 40 * MIB,
                    restore_bytes: 0,
                },
                1024 * MIB,
                live,
                results,
            )
        };
        assert!(check(disk, 34 * MIB).is_ok());
        assert!(check(ram, 34 * MIB).is_err_and(|why| why.contains("live memory")));
        assert!(check(ram, 256 * MIB).is_ok());
    }

    #[test]
    fn deferred_results_are_reserved_against_live_memory() {
        let plan = EvidencePlan::default();
        let disk = ResultsSpace {
            free: Some(8 * 1024 * MIB),
            inodes: None,
            memory_backed: false,
        };
        let check = |restore_bytes| {
            plan.check_next(
                30,
                Duration::from_secs(300),
                Retained {
                    logged: 0,
                    restore_bytes,
                },
                1024 * MIB,
                64 * MIB,
                disk,
            )
        };
        assert!(check(0).is_ok());
        assert!(check(64 * MIB).is_err_and(|reason| reason.contains("live memory")));
        assert!(check(u64::MAX).is_err());
    }

    #[test]
    fn the_memory_module_budget_applies_before_any_part_of_a_pass() {
        let plan = EvidencePlan {
            pass_seconds: 48,
            working_bytes: 120 * MIB,
            memory_workload_bytes: 120 * MIB,
            stream_kib: 128,
            compact_kib: 64,
            events: 208,
        };
        let disk = ResultsSpace {
            free: Some(16 << 30),
            inodes: None,
            memory_backed: false,
        };
        let check = |live| {
            plan.check_next(
                0,
                Duration::ZERO,
                Retained::default(),
                512 * MIB,
                live,
                disk,
            )
        };
        assert!(check(256 * MIB).is_err_and(|why| why.contains("25%")));
        let growth = plan.cost(1, 48).memory - plan.cost(0, 0).memory;
        assert!(check(480 * MIB + growth).is_ok());
        assert!(check(480 * MIB + growth - 1).is_err());
    }

    #[test]
    fn target_may_expire_before_the_minimum_number_of_passes() {
        let plan = EvidencePlan {
            pass_seconds: 70,
            ..EvidencePlan::default()
        };
        assert_eq!(pass_count(Duration::from_secs(120), 0), 2);
        assert_eq!(
            plan.project(Duration::from_secs(120)).memory,
            plan.cost(2, 140).memory
        );
        assert_eq!(
            plan.project(Duration::from_secs(200)).memory,
            plan.cost(2, 200).memory
        );
    }
}
