//! Descriptive parallel scaling. Pair runs of each kernel inside a cycle before
//! combining cycles. Never infer a physical core count or a better thread limit.

use super::{check_cpu_work, close_positive, kernel_stream::CPU, ComparisonCoverage};
use crate::Bundle;
use darcbench_protocol::{
    metrics::{ModuleStatus, WarningCode},
    Metric, ModuleResult, Profile,
};
use serde::Serialize;
use std::collections::BTreeMap;

const ID: &str = "cpu.mixed";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CpuScaling {
    /// Logical workers requested by the multi-worker shape.
    pub workers: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affinity_topology: Option<darcbench_inventory::cpu::AffinityTopology>,
    pub cycles: usize,
    /// Includes all degraded CPU results contributing to this description.
    pub degraded_cycles: usize,
    pub kernels: Vec<KernelScaling>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KernelScaling {
    pub key: &'static str,
    /// Median of multi / single across matched cycles.
    pub speedup: f64,
    /// Speedup divided by the worker count. It can exceed one.
    pub efficiency: f64,
    pub min_speedup: f64,
    pub max_speedup: f64,
    /// Change at most one timed observation per shape per cycle at fixed n.
    /// These bounds describe sensitivity, without a probability interpretation.
    pub speedup_after_one_replacement: [f64; 2],
}

struct Estimate {
    center: f64,
    low: f64,
    high: f64,
}

fn middle(sorted: &[f64]) -> f64 {
    let i = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        sorted[i - 1].midpoint(sorted[i])
    } else {
        sorted[i]
    }
}

fn estimate(mut values: Vec<f64>) -> Option<Estimate> {
    if values.len() < 3 || !values.iter().all(|v| v.is_finite() && *v > 0.0) {
        return None;
    }
    values.sort_unstable_by(f64::total_cmp);
    // One replacement moves either central rank by at most one place.
    // Removing the largest and inserting a minimum reaches the lower
    // bound. The upper bound follows by replacing a minimum with a maximum.
    let n = values.len();
    Some(Estimate {
        center: middle(&values),
        low: middle(&values[..n - 2]),
        high: middle(&values[2..]),
    })
}

fn measured(m: &Metric) -> Option<Estimate> {
    let rates: Vec<_> = m
        .samples
        .iter()
        .filter(|s| !s.warmup)
        .map(|s| s.value)
        .collect();
    if rates.len() != m.summary.n {
        return None;
    }
    let value = estimate(rates)?;
    (close_positive(value.center, m.value) && close_positive(value.center, m.summary.median))
        .then_some(value)
}

fn paired(single: Estimate, multi: Estimate) -> Option<Estimate> {
    let ratio = Estimate {
        center: multi.center / single.center,
        low: multi.low / single.high,
        high: multi.high / single.low,
    };
    (ratio.low > 0.0
        && ratio.high.is_finite()
        && ratio.low <= ratio.center
        && ratio.center <= ratio.high)
        .then_some(ratio)
}

fn kernel(
    key: &'static str,
    cycles: &BTreeMap<u32, &ModuleResult>,
    workers: u64,
) -> Option<KernelScaling> {
    let single = format!("{key}.single");
    let multi = format!("{key}.multi");
    let mut centers = Vec::with_capacity(cycles.len());
    let mut low = Vec::with_capacity(cycles.len());
    let mut high = Vec::with_capacity(cycles.len());
    for module in cycles.values() {
        let one = measured(module.metric(&single)?)?;
        let all = measured(module.metric(&multi)?)?;
        let ratio = paired(one, all)?;
        centers.push(ratio.center);
        low.push(ratio.low);
        high.push(ratio.high);
    }
    centers.sort_unstable_by(f64::total_cmp);
    low.sort_unstable_by(f64::total_cmp);
    high.sort_unstable_by(f64::total_cmp);
    let speedup = middle(&centers);
    let efficiency = speedup / workers as f64;
    (efficiency > 0.0).then_some(KernelScaling {
        key,
        speedup,
        efficiency,
        min_speedup: *centers.first()?,
        max_speedup: *centers.last()?,
        speedup_after_one_replacement: [middle(&low), middle(&high)],
    })
}

/// Compute the optional CPU projection without building all report tables.
/// The caller verifies the recording before using the returned diagnostics.
pub fn cpu_scaling_diagnostics(bundle: &Bundle) -> Option<CpuScaling> {
    if !bundle.run.modules.iter().any(|m| m.id.as_str() == ID) {
        return None;
    }
    scaling(bundle, &super::comparison_coverage(bundle).ok()?)
}

pub(crate) fn scaling(bundle: &Bundle, coverage: &ComparisonCoverage<'_>) -> Option<CpuScaling> {
    let mut plan = bundle.run.modules.iter().filter(|m| m.id.as_str() == ID);
    let target = plan.next()?;
    if target.version != "4.0.0" || plan.next().is_some() || coverage.changed.contains(ID) {
        return None;
    }
    let mut cycles = BTreeMap::new();
    let mut workers = None;
    for (index, module) in bundle
        .modules
        .iter()
        .enumerate()
        .filter(|(_, m)| m.module.id.as_str() == ID)
    {
        let n = module.context.get("threads")?.as_u64()?;
        if n < 2
            || n != *workers.get_or_insert(n)
            || module.module != *target
            || module
                .warnings
                .iter()
                .any(|w| w.code == WarningCode::ValidationFailed)
            || !matches!(
                module.status,
                ModuleStatus::Completed | ModuleStatus::Degraded
            )
            || cycles.insert(module.cycle, module).is_some()
        {
            return None;
        }
        check_cpu_work(module, index).ok()?;
    }
    let workers = workers?;
    if !cycles
        .keys()
        .enumerate()
        .all(|(i, &cycle)| i == cycle as usize)
        || bundle
            .modules
            .iter()
            .any(|m| !cycles.contains_key(&m.cycle))
        || bundle
            .telemetry
            .cycle_windows
            .iter()
            .any(|w| !cycles.contains_key(&w.cycle))
        || ((cycles.len() > 1
            || bundle.run.cycle_target_minutes.is_some()
            || bundle.run.profile == Profile::Endurance)
            && coverage.incomplete.contains(ID))
    {
        return None;
    }
    let kernels = CPU
        .iter()
        .map(|&(key, _, _)| kernel(key, &cycles, workers))
        .collect::<Option<_>>()?;
    Some(CpuScaling {
        workers,
        affinity_topology: bundle
            .environment
            .cpu
            .affinity_topology()
            .filter(|_| workers == bundle.environment.cpu.logical_cpus as u64),
        cycles: cycles.len(),
        degraded_cycles: cycles
            .values()
            .filter(|m| m.status == ModuleStatus::Degraded)
            .count(),
        kernels,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::evidence::{contract_tests::cpu_fixture, io_tests::quick_bundle};

    #[test]
    fn one_replacement_matches_exhaustive_changes_in_both_shapes() {
        for n in 3..=16 {
            let values: Vec<_> = (0..n).map(|i| ((i * 7 + n) % 11 + 1) as f64).collect();
            let result = estimate(values.clone()).unwrap();
            let mut all = vec![];
            for index in 0..n {
                for next in [0.01, 4.0, 12.0, 100.0] {
                    let mut candidate = values.clone();
                    candidate[index] = next;
                    candidate.sort_by(f64::total_cmp);
                    all.push(middle(&candidate));
                }
            }
            all.sort_by(f64::total_cmp);
            assert_eq!(result.low, all[0]);
            assert_eq!(result.high, *all.last().unwrap());
            let multi = estimate(values.iter().map(|v| v * 2.0).collect()).unwrap();
            let ratio = paired(result, multi).unwrap();
            assert_eq!(ratio.center, 2.0);
            let ratios = all
                .iter()
                .flat_map(|a| all.iter().map(move |b| b * 2.0 / a));
            assert_eq!(ratios.clone().min_by(f64::total_cmp), Some(ratio.low));
            assert_eq!(ratios.max_by(f64::total_cmp), Some(ratio.high));
        }
        assert!(estimate(vec![1., 2.]).is_none());
        assert!(estimate(vec![1., f64::NAN, 3.]).is_none());
        assert!(estimate(vec![0., 1., 2.]).is_none());
    }

    #[test]
    fn valid_pairs_use_all_and_only_timed_rates() {
        let mut b = quick_bundle(cpu_fixture("4.0.0"));
        let c = ComparisonCoverage::default();
        let one = scaling(&b, &c).unwrap();
        assert_eq!(cpu_scaling_diagnostics(&b), Some(one.clone()));
        assert_eq!(
            crate::performance_diagnostics(&b).cpu_scaling,
            Some(one.clone())
        );
        assert_eq!((one.cycles, one.workers, one.kernels.len()), (1, 8, 5));
        for k in &one.kernels {
            let single = b.modules[0].metric(&format!("{}.single", k.key)).unwrap();
            let multi = b.modules[0].metric(&format!("{}.multi", k.key)).unwrap();
            assert!(close_positive(k.speedup, multi.value / single.value));
            assert_eq!(k.efficiency, k.speedup / 8.);
        }
        let mut later = b.modules[0].clone();
        later.cycle = 1;
        later.metrics.reverse();
        b.modules.push(later);
        let two = scaling(&b, &c).unwrap();
        assert_eq!(two.cycles, 2);
        assert_eq!(two.kernels, one.kernels);
        b.modules[1].metrics[0].samples.clear();
        assert!(scaling(&b, &c).is_none());
    }

    #[test]
    fn cycling_reports_and_saved_reviews_require_complete_cpu_comparison_facts() {
        let mut b = quick_bundle(cpu_fixture("4.0.0"));
        b.run.workload_profile = Some(Profile::Endurance);
        b.run.cycle_target_minutes = Some(3);
        let mut second = b.modules[0].clone();
        second.cycle = 1;
        b.modules.push(second);
        assert!(cpu_scaling_diagnostics(&b).is_none());
        assert!(crate::performance_diagnostics(&b).cpu_scaling.is_none());
        let env = b.comparison_environment();
        let missing =
            crate::bundle::attach_comparability_records(&mut b.modules, &b.meta, &env, &|_| {
                crate::evidence::comparability_keys(ID, "4.0.0")
                    .unwrap()
                    .iter()
                    .map(|k| k.to_string())
                    .collect()
            });
        assert!(missing.is_empty(), "{missing:?}");
        let cpu = cpu_scaling_diagnostics(&b).unwrap();
        assert_eq!(cpu.cycles, 2);
        assert_eq!(crate::performance_diagnostics(&b).cpu_scaling, Some(cpu));
        b.telemetry.cycle_windows.push(crate::bundle::CycleWindow {
            cycle: 2,
            start: 0,
            end: 1,
        });
        assert!(cpu_scaling_diagnostics(&b).is_none());
        b.telemetry.cycle_windows.pop();
        b.modules[1]
            .context
            .remove(crate::bundle::COMPARABILITY_CONTEXT_KEY);
        assert!(cpu_scaling_diagnostics(&b).is_none());
    }

    #[test]
    fn retain_noisy_pairs_with_a_count_but_withhold_on_failed_validation() {
        let mut b = quick_bundle(cpu_fixture("4.0.0"));
        b.environment.cpu.logical_cpus = 8;
        b.environment.cpu.affinity_cpu_ids = Some((0..8).collect());
        b.environment.cpu.affinity_cpu_count = Some(8);
        b.environment.cpu.physical_cores = Some(4);
        b.environment.cpu.smt_enabled = Some(true);
        b.modules[0].status = ModuleStatus::Degraded;
        b.modules[0]
            .warnings
            .push(darcbench_protocol::metrics::Warning {
                code: WarningCode::HighVariance,
                metric_key: Some("integer_sort.multi".into()),
                message: "test".into(),
            });
        let report = cpu_scaling_diagnostics(&b).unwrap();
        assert_eq!(report.degraded_cycles, 1);
        assert_eq!(report.affinity_topology.unwrap().reported_cores, 4);
        b.environment.cpu.smt_enabled = None;
        assert!(cpu_scaling_diagnostics(&b)
            .unwrap()
            .affinity_topology
            .is_none());
        let w = b.modules[0].warnings.last_mut().unwrap();
        w.code = WarningCode::ValidationFailed;
        w.metric_key = None;
        assert!(cpu_scaling_diagnostics(&b).is_none());
        assert!(crate::performance_diagnostics(&b).cpu_scaling.is_none());
    }

    #[test]
    fn ratio_is_paired_before_aggregation_and_preserves_the_spread() {
        let mut modules = vec![cpu_fixture("4.0.0"); 3];
        // Ratios 1, 8 and 2. Dividing pooled medians would give 8.
        for (module, (single, multi)) in modules.iter_mut().zip([(1., 1.), (2., 16.), (10., 20.)]) {
            for metric in &mut module.metrics {
                let rate = if metric.key.ends_with(".multi") {
                    multi
                } else {
                    single
                };
                for s in &mut metric.samples {
                    s.value = if s.warmup { 9999. } else { rate };
                }
                metric.value = rate;
                metric.summary.median = rate;
            }
        }
        let cycles = modules
            .iter()
            .enumerate()
            .map(|(i, m)| (i as u32, m))
            .collect();
        let item = kernel("integer_sort", &cycles, 4).unwrap();
        assert_eq!(
            (item.min_speedup, item.speedup, item.max_speedup),
            (1., 2., 8.)
        );
        assert_eq!(item.efficiency, 0.5);
        assert_eq!(item.speedup_after_one_replacement, [2., 2.]);
        let mut bad = modules[0].metrics[0].clone();
        bad.summary.n += 1;
        assert!(measured(&bad).is_none());
        bad.summary.n -= 1;
        bad.value *= 2.;
        assert!(measured(&bad).is_none());
    }

    #[test]
    fn gaps_changes_and_duplicates_withhold_scaling() {
        let mut b = quick_bundle(cpu_fixture("4.0.0"));
        let mut c = ComparisonCoverage::default();
        b.modules.push(b.modules[0].clone());
        assert!(scaling(&b, &c).is_none());
        b.modules[1].cycle = 2;
        assert!(scaling(&b, &c).is_none());
        b.modules[1].cycle = 1;
        c.incomplete.insert(ID);
        assert!(scaling(&b, &c).is_none());
        c.incomplete.clear();
        c.changed.insert(ID);
        assert!(scaling(&b, &c).is_none());
        c.changed.clear();
        b.modules[1].context.insert("threads".into(), 4.into());
        assert!(scaling(&b, &c).is_none());
        b.modules[1].context.insert("threads".into(), 8.into());
        b.modules[1].status = ModuleStatus::Cancelled;
        assert!(scaling(&b, &c).is_none());
        b.modules.pop();
        b.run.profile = Profile::Endurance;
        c.incomplete.insert(ID);
        assert!(scaling(&b, &c).is_none());
        c.incomplete.clear();
        b.modules[0].context.insert("threads".into(), 1.into());
        assert!(scaling(&b, &c).is_none());
        assert!(scaling(&quick_bundle(cpu_fixture("3.0.0")), &c).is_none());
    }
}
