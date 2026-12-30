//! Freeze the batch before the first warm-up. All probes, including
//! outliers, spend the same phase quota and appear in acquisition order.
//! Arithmetic uses whole synchronous batches and integer nanoseconds.

use super::{ModuleError, ModuleReporter, Workload, MIN_LATENCY_SAMPLES};
use std::io;

const REPEATS: u64 = 3;

impl Workload {
    fn initial_batches(&self) -> u64 {
        // QD1 tails are the only shapes with a minimum useful sample count.
        // Avoid extrapolating one synchronous 4 KiB request to the full target.
        if self.latency_key.is_some() {
            16
        } else {
            1
        }
    }

    pub(super) fn can_probe(&self, target_ms: u64) -> bool {
        let limit = self.operation_limit(target_ms);
        let first = self.initial_batches() * self.queue_depth as u64;
        limit >= REPEATS * first
            && (self.latency_key.is_none() || limit >= MIN_LATENCY_SAMPLES as u64)
    }
}

pub(super) struct Calibration {
    pub(super) operations: u64,
    pub(super) probe_ops: u64,
    pub(super) elapsed_ns: Vec<u64>,
    pub(super) limited: bool,
    pub(super) selection: &'static str,
}

pub(super) fn calibrate_batches(
    workload: &Workload,
    target_ms: u64,
    reporter: &dyn ModuleReporter,
    mut probe: impl FnMut(u32, u64) -> io::Result<u64>,
) -> Result<Calibration, ModuleError> {
    if !workload.can_probe(target_ms) {
        return Err(ModuleError::Precondition(
            "storage budget cannot fund the initial probes".into(),
        ));
    }
    let depth = workload.queue_depth as u64;
    let limit = workload.operation_limit(target_ms);
    let target = u128::from(target_ms) * 1_000_000;
    let mut batches = workload.initial_batches();
    let mut elapsed_ns = Vec::new();
    let mut probe_ops = 0;
    let mut limited = false;
    let median = loop {
        let mut group = [0; REPEATS as usize];
        for time in &mut group {
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            let ops = batches * depth;
            let result = probe(elapsed_ns.len() as u32, ops);
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            *time = result
                .map_err(|e| ModuleError::Workload(format!("{} calibration: {e}", workload.key)))?;
            if *time == 0 {
                return Err(ModuleError::Workload(format!(
                    "{} calibration clock did not advance",
                    workload.key
                )));
            }
            probe_ops += ops;
            elapsed_ns.push(*time);
        }
        group.sort_unstable();
        let median = u128::from(group[1]);
        if 4 * median >= target {
            break median;
        }
        // Double at minimum. Do not measure a tiny remainder or truncate
        // one of the three observations to spend the last few operations.
        let available = (limit - probe_ops) / (REPEATS * depth);
        let requested = (u128::from(batches) * target / (4 * median))
            .clamp(u128::from(2 * batches), u128::from(16 * batches))
            as u64;
        limited |= available < requested;
        if available < 2 * batches {
            break median;
        }
        batches = requested.min(available);
    };

    // Round half up, in whole batches. Before projecting to 100 actual
    // QD1 requests, bound the predicted duration to four target windows.
    // Persistently slow devices keep the shorter count and withhold p99.
    let work = u128::from(batches) * target;
    let projected = (work + median / 2) / median;
    let minimum = MIN_LATENCY_SAMPLES as u64;
    let (operations, selection) = if projected >= u128::from(limit / depth) {
        limited = true;
        (limit, "phase_limit")
    } else {
        let ops = (projected as u64).max(1) * depth;
        if workload.latency_key.is_none() || ops >= minimum {
            (ops, "target")
        } else if median * u128::from(minimum) <= 4 * work {
            (minimum, "tail_floor")
        } else {
            (ops, "slow_tail")
        }
    };
    Ok(Calibration {
        operations,
        probe_ops,
        elapsed_ns,
        limited,
        selection,
    })
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::WORKLOADS;
    use super::*;
    use crate::module::NullReporter;

    // Synthetic service times, with optional interference on one clock
    // in every group. A single extreme can never pick the final batch.
    #[test]
    fn random_qd1_bases_coverage_on_real_work_with_a_slow_device_guard() {
        for w in WORKLOADS.iter().filter(|w| w.latency_key.is_some()) {
            for (ns, expected, selection) in [
                (200_000, 1000, "target"),
                (2_000_000, 100, "target"),
                (2_020_000, 100, "tail_floor"), // 99 projected
                (2_100_000, 100, "tail_floor"), // 95 projected
                (8_000_000, 100, "tail_floor"),
                (8_000_001, 25, "slow_tail"),
                (100_000_000, 2, "slow_tail"),
            ] {
                for slot in 0..3 {
                    for spike in [1, 3_000_000_000] {
                        let mut seen = vec![];
                        let c = calibrate_batches(w, 200, &NullReporter::default(), |i, ops| {
                            assert_eq!(i as usize, seen.len());
                            let t = if i % 3 == slot { spike } else { ops * ns };
                            seen.push(t);
                            Ok(t)
                        })
                        .unwrap();
                        assert_eq!(c.elapsed_ns, seen);
                        assert_eq!(c.operations, expected, "{} at {ns} ns", w.key);
                        assert_eq!(c.selection, selection);
                        assert!(!c.limited);
                    }
                }
            }
        }
    }

    #[test]
    fn stop_before_a_probe_remainder_smaller_than_three_doubled_batches() {
        let mut sizes = Vec::new();
        let c = calibrate_batches(&WORKLOADS[1], 200, &NullReporter::default(), |i, ops| {
            sizes.push(ops);
            Ok([1, 20, 40][i as usize / 3] * 1_000_000)
        })
        .unwrap();
        assert_eq!(sizes, [1, 1, 1, 16, 16, 16, 40, 40, 40]);
        assert_eq!(c.probe_ops, 171);
        assert_eq!(c.operations, 200);
        assert!(c.limited);
        assert_eq!(c.selection, "target");
    }

    #[test]
    fn a_shrunk_triple_stays_equal_and_consumes_at_most_one_phase() {
        let mut sizes = Vec::new();
        let c = calibrate_batches(&WORKLOADS[1], 200, &NullReporter::default(), |_, ops| {
            sizes.push(ops);
            Ok(100)
        })
        .unwrap();
        assert_eq!(sizes, [1, 1, 1, 16, 16, 16, 63, 63, 63]);
        assert_eq!(c.probe_ops, 240);
        assert_eq!(c.operations, 240);
        assert!(c.limited);
        assert_eq!(c.selection, "phase_limit");
    }

    #[test]
    fn stop_on_the_first_missing_timer_or_io_error_even_during_confirmation() {
        for failed in 0..6 {
            for io_error in [true, false] {
                let mut calls = 0;
                let c = calibrate_batches(&WORKLOADS[1], 200, &NullReporter::default(), |i, _| {
                    calls += 1;
                    if i < failed {
                        Ok(1000)
                    } else if io_error {
                        Err(io::Error::other("probe failure"))
                    } else {
                        Ok(0)
                    }
                });
                assert!(matches!(c, Err(ModuleError::Workload(_))));
                assert_eq!(calls, failed + 1);
            }
        }
        let c = calibrate_batches(
            &WORKLOADS[1],
            1,
            &NullReporter::default(),
            |_, _| unreachable!(),
        );
        assert!(matches!(c, Err(ModuleError::Precondition(_))));
    }
}
