//! Frozen search and timing contracts. Recompute the batch from the signed
//! probes without calling the producer or inferring any old missing timers.

use super::{schedule, ModuleResult, Profile};

/// Independently reconstruct a confirmed batch and account for
/// the full elapsed time of all probes, including discarded extremes.
pub(super) fn confirmed_batch(probes: &serde_json::Value, target: f64) -> Option<(u64, f64)> {
    const LIMIT: u64 = 1 << 24;
    let steps = probes.as_array()?;
    if !(1..=25).contains(&steps.len()) {
        return None;
    }
    let threshold = target / 4.0;
    let mut n = 1;
    let mut total_ms = 0.0;
    for (index, step) in steps.iter().enumerate() {
        let times = step.get("elapsed_ms")?.as_array()?;
        if step.get("iterations")?.as_u64()? != n || !(1..=3).contains(&times.len()) {
            return None;
        }
        let mut t = [0.0; 3];
        for (slot, value) in t.iter_mut().zip(times) {
            *slot = value.as_f64().filter(|x| x.is_finite() && *x > 0.0)?;
            total_ms += *slot;
        }
        let agree = t[1] >= threshold && t[0].max(t[1]) <= 2.0 * t[0].min(t[1]);
        let selected_ms = match times.len() {
            1 if t[0] < threshold => t[0],
            2 if t[0] >= threshold && agree => (t[0] + t[1]) / 2.0,
            3 if t[0] >= threshold && !agree => t[2].clamp(t[0].min(t[1]), t[0].max(t[1])),
            _ => return None,
        };
        if selected_ms >= threshold || n == LIMIT {
            let batch = ((n as f64 * (target / selected_ms)).round() as u64).clamp(1, LIMIT);
            return (index + 1 == steps.len()).then_some((batch, total_ms));
        }
        n = ((n as f64 * (threshold / selected_ms).clamp(2.0, 16.0)) as u64).min(LIMIT);
    }
    None
}

pub(super) fn confirmed_kernel(m: &ModuleResult) -> bool {
    matches!(
        (m.module.id.as_str(), m.module.version.as_str()),
        ("cpu.mixed", "1.2.0" | "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0")
            | ("memory.bandwidth", "3.1.0" | "3.1.1" | "3.1.2" | "4.0.0")
    )
}

/// An absent batch leaves the iteration count unknown. The clock then
/// charges no time for unrecorded probes.
#[derive(Default)]
pub(super) struct RuntimeCalibration {
    pub(super) iterations: Option<f64>,
    elapsed_ms: f64,
}

/// A runtime can withhold a metric after the final checksum even when it
/// has already reported the invocations and committed the calibration.
pub(super) fn runtime_batch(
    m: &ModuleResult,
    key: &str,
    workload: Profile,
) -> Option<RuntimeCalibration> {
    let id = m.module.id.as_str();
    if !super::RuntimeContract::lookup(id, &m.module.version)
        .is_some_and(super::RuntimeContract::calibrated)
    {
        return Some(RuntimeCalibration::default());
    }
    let (count, elapsed_ms) = match (id, key) {
        ("php.runtime", _) if key != "startup.cold" => super::contracts::php_batch(
            m.context.get("calibration")?.get(key)?,
            schedule(workload).2 as f64,
        ),
        ("node.runtime", "async.fileio") => super::contracts::node_batch(m, workload),
        _ => return Some(RuntimeCalibration::default()),
    }?;
    Some(RuntimeCalibration {
        iterations: Some(count as f64),
        elapsed_ms,
    })
}

/// Newer kernels commit every probe and the final count. For older versions
/// an uncapped count proves only that one probe crossed a quarter target.
pub(crate) fn calibration_floor_ms(m: &ModuleResult, key: &str, workload: Profile) -> Option<f64> {
    let suffix = match (m.module.id.as_str(), m.module.version.as_str()) {
        ("php.runtime" | "node.runtime", _) => {
            return Some(runtime_batch(m, key, workload)?.elapsed_ms);
        }
        ("web.static", "2.0.0" | "2.0.1" | "2.1.0" | "2.1.1" | "2.1.2" | "2.2.0")
            if key == "latency.small_mean" =>
        {
            let probes = m.context.get("latency_probes")?.as_array()?.len();
            let phase = schedule(workload).2.max(300);
            return (1..=5)
                .contains(&probes)
                .then_some(phase as f64 * probes as f64);
        }
        ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0") => {
            return super::io_validation::storage::calibration_floor_ms(m, key, workload);
        }
        ("cpu.mixed", "1.1.1" | "1.1.2" | "1.2.0" | "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0") => {
            "iterations"
        }
        ("memory.bandwidth", "3.0.0" | "3.0.1" | "3.1.0" | "3.1.1" | "3.1.2" | "4.0.0") => "passes",
        _ => return Some(0.0),
    };
    let count = m
        .context
        .get("calibration")?
        .get(format!("{key}.{suffix}"))?
        .as_u64()?;
    let target = schedule(workload).2 as f64;
    if confirmed_kernel(m) {
        let trace = m.context.calibration_trace(key)?;
        let (selected, elapsed) = confirmed_batch(&trace, target)?;
        return (selected == count && elapsed.is_finite()).then_some(elapsed);
    }
    Some(if (1..1 << 24).contains(&count) {
        target / 4.0
    } else {
        0.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disputed_timers_count_even_when_they_cannot_select_the_batch() {
        let trace = json!([
            {"iterations":1,"elapsed_ms":[1005.0,5.0,5.0]},
            {"iterations":10,"elapsed_ms":[50.0,50.0]}
        ]);
        assert_eq!(confirmed_batch(&trace, 200.0), Some((40, 1115.0)));
        for wrong in [
            json!([{"iterations":1,"elapsed_ms":[50.0]}]),
            json!([{"iterations":1,"elapsed_ms":[50.0,100.0,100.0]}]),
            json!([{"iterations":1,"elapsed_ms":[50.0,100.01]}]),
            json!([{"iterations":1,"elapsed_ms":[50.0,49.999]}]),
            json!([{"iterations":1,"elapsed_ms":[50.0,0.0,50.0]}]),
            json!([{"iterations":1,"elapsed_ms":[49.999,50.0,50.0]}]),
        ] {
            assert_eq!(confirmed_batch(&wrong, 200.0), None);
        }
        let exact = json!([{"iterations":1, "elapsed_ms":[50.0,100.0]}]);
        assert_eq!(confirmed_batch(&exact, 200.0), Some((3, 150.0)));
    }

    #[test]
    fn bounded_search_reaches_the_ceiling_only_after_the_final_timer() {
        let mut trace: Vec<_> = (0..=24)
            .map(|i| json!({"iterations":1<<i,"elapsed_ms":[25.0]}))
            .collect();
        assert_eq!(
            confirmed_batch(&json!(trace), 200.0),
            Some((1 << 24, 625.0))
        );
        trace.pop();
        assert_eq!(confirmed_batch(&json!(trace), 200.0), None);
    }
}
