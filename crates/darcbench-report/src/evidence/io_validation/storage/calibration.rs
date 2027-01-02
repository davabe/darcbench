//! Reconstruct the storage 4.0 search from the recorded operations and
//! durations alone. All comparisons and rounding use integer nanoseconds.

use super::{Counts, Plan, Shape};
use crate::StorageCalibration;
use serde::Deserialize;

#[derive(Deserialize)]
struct Trace<'a> {
    ramp_elapsed_ns: u64,
    probe_elapsed_ns: Vec<u64>,
    repetition_selection: &'a str,
}

/// Compute the exact setup charge known from the trace. Unmeasured setup
/// such as sync_all can only add time. A discarded outlier still counts.
pub(super) fn replay(
    shape: &Shape,
    counts: &Counts,
    plan: &Plan<'_>,
) -> Option<StorageCalibration> {
    let policy = plan.module.context.get("plan")?;
    if policy.get("calibration_policy")?.as_str()? != "median_of_three_v1"
        || policy.get("target_rep_ms")?.as_u64()? != plan.target_ms
        || counts.phase_operation_limit != shape.limit
        || counts.synchronous_jobs != shape.depth
        || counts.probe_batches.len() != counts.probe_count
        || !(3..=45).contains(&counts.probe_count)
    {
        return None;
    }
    let raw = plan.module.context.get("io_counts")?.get(shape.key)?;
    let trace = Trace::deserialize(raw).ok()?;
    let times = &trace.probe_elapsed_ns;
    if trace.ramp_elapsed_ns == 0
        || times.len() != counts.probe_count
        || !times.len().is_multiple_of(3)
        || times.contains(&0)
    {
        return None;
    }

    let elapsed = times
        .iter()
        .try_fold(trace.ramp_elapsed_ns, |sum, &ns| sum.checked_add(ns))?;
    let target = u128::from(plan.target_ms) * 1_000_000;
    let mut used = 0;
    let mut capped = false;
    let mut expected = if shape.tail.is_some() {
        16
    } else {
        shape.depth
    };
    let groups = counts.probe_batches.as_chunks::<3>().0;
    let readings = times.as_chunks::<3>().0;
    for (step, (sizes, clocks)) in groups.iter().zip(readings).enumerate() {
        if *sizes != [expected; 3] {
            return None;
        }
        used += 3 * expected;
        if used > shape.limit {
            return None;
        }
        let mut sorted = *clocks;
        sorted.sort_unstable();
        let median = u128::from(sorted[1]);
        let batches = expected / shape.depth;
        let work = target * u128::from(batches);
        if median < target / 4 {
            let remaining = (shape.limit - used) / shape.depth / 3;
            let request = (work / median / 4)
                .max(u128::from(2 * batches))
                .min(u128::from(16 * batches)) as u64;
            capped |= request > remaining;
            if remaining >= 2 * batches {
                expected = request.min(remaining) * shape.depth;
                continue;
            }
        }
        if 3 * (step + 1) != times.len() || used != counts.probe_operations {
            return None;
        }
        // Nearest whole batch, with an exact half rounded upwards.
        let scaled = (work / median + u128::from(2 * (work % median) >= median)).max(1);
        let natural = scaled * u128::from(shape.depth);
        let (ops, reason) = if natural >= u128::from(shape.limit) {
            capped = true;
            (shape.limit, "phase_limit")
        } else if shape.tail.is_some() && natural < 100 {
            // 100 predicted IOs in <= 4 targets, at depth one.
            if median * 25 <= work {
                (100, "tail_floor")
            } else {
                (natural as u64, "slow_tail")
            }
        } else {
            (natural as u64, "target")
        };
        return (ops == counts.operations_per_repetition
            && reason == trace.repetition_selection
            && capped == counts.budget_limited)
            .then_some(StorageCalibration {
                key: shape.key,
                target_ms: plan.target_ms,
                probe_count: times.len(),
                final_probe_operations: expected,
                final_probe_elapsed_ns: *clocks,
                projected_operations: u64::try_from(natural).ok()?,
                operations_per_repetition: ops,
                selection: reason,
                budget_limited: capped,
                setup_ns: elapsed,
            });
    }
    None
}
