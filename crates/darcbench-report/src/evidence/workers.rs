//! Validate the fixed worker contract against the inventory from this run.
//! An earlier agent could resolve parallelism again between Endurance cycles.

use super::InconsistentMetric;
use darcbench_protocol::{metrics::ModuleStatus, ModuleResult};
use serde_json::Value;

pub(super) fn fixed(m: &ModuleResult) -> bool {
    matches!(
        (m.module.id.as_str(), m.module.version.as_str()),
        (
            "cpu.mixed",
            "1.1.2" | "1.2.0" | "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0"
        ) | (
            "memory.bandwidth",
            "3.0.1" | "3.1.0" | "3.1.1" | "3.1.2" | "4.0.0"
        )
    )
}

pub(super) fn check(bundle: &crate::Bundle) -> Result<(), InconsistentMetric> {
    let cpu = &bundle.environment.cpu;
    let platform = &bundle.environment.platform;
    let unresolved = darcbench_inventory::cpu::CpuQuota::from_inventory(&bundle.environment)
        == darcbench_inventory::cpu::CpuQuota::Unresolved;
    if let Some(chain) = &platform.cgroup_cpu_budgets {
        let rate = chain
            .iter()
            .map(|q| q.quota_us as f64 / q.period_us as f64)
            .reduce(f64::min);
        if unresolved || chain.iter().any(|q| !q.is_valid()) || platform.cgroup_cpu_limit != rate {
            return Err(InconsistentMetric {
                module_index: 0,
                metric_index: 0,
                field: "environment.platform.cgroup_cpu_budgets",
            });
        }
    }
    for (module_index, m) in bundle.modules.iter().enumerate() {
        if !matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded) {
            continue;
        }
        let workload = (m.module.id.as_str(), m.module.version.as_str());
        let fixed = fixed(m);
        // A blocked preflight may record missing readings. A successful cycle
        // with the fixed allocation guard could not have started without them.
        let guarded = bundle.run.cycle_target_minutes.is_some()
            && (fixed
                || matches!(
                    workload,
                    ("storage.mixed", "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0")
                ));
        if !fixed && !guarded {
            continue;
        }
        let mismatch = |field| InconsistentMetric {
            module_index,
            metric_index: 0,
            field,
        };
        if guarded && unresolved {
            return Err(mismatch("environment.platform.cgroup_cpu_limit"));
        }
        let workers = cpu.logical_cpus;
        if (guarded && cpu.affinity_cpu_ids.is_none())
            || cpu.affinity_cpu_ids.as_ref().map(Vec::len) != cpu.affinity_cpu_count
            || cpu.affinity_cpu_count.is_some_and(|n| workers > n)
            || cpu
                .affinity_cpu_ids
                .as_ref()
                .is_some_and(|ids| ids.windows(2).any(|pair| pair[0] >= pair[1]))
        {
            return Err(mismatch("environment.cpu.affinity_cpu_ids"));
        }
        if workers == 0
            || platform
                .cgroup_cpu_limit
                .is_some_and(|q| !q.is_finite() || q <= 0.0 || workers > q.ceil() as usize)
        {
            return Err(mismatch("environment.cpu.logical_cpus"));
        }
        if !fixed {
            continue;
        }
        if m.context.get("threads").and_then(Value::as_u64) != Some(workers as u64)
            || m.context.get("threads_fixed").and_then(Value::as_bool) != Some(true)
        {
            return Err(mismatch("context.threads"));
        }
        let arch = platform.architecture.as_str();
        let target = format!("{arch}-{}", platform.os);
        if m.context.get("build_target").and_then(Value::as_str) != Some(target.as_str())
            || bundle.meta.build_target.split('-').next() != Some(arch)
        {
            return Err(mismatch("context.build_target"));
        }
        if m.module.id.as_str() == "cpu.mixed" {
            let valid = if matches!(
                m.module.version.as_str(),
                "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0"
            ) {
                complete_dispatch(m, arch)
            } else {
                dispatch(m, arch)
            };
            if !valid {
                return Err(mismatch("context.isa_dispatch"));
            }
        }
    }
    Ok(())
}

/// The other signed runtime flags are part of the comparison even though
/// they are not prerequisites for SHA-256 acceleration.
pub(super) fn complete_dispatch(m: &ModuleResult, arch: &str) -> bool {
    if !dispatch(m, arch) {
        return false;
    }
    let Some(features) = m.context.get("isa_dispatch").and_then(Value::as_object) else {
        return false;
    };
    match arch {
        "x86_64" => {
            features.len() == 11
                && ["aes", "avx2", "avx512f", "vaes", "pclmulqdq", "bmi2"]
                    .iter()
                    .all(|key| features.get(*key).is_some_and(Value::is_boolean))
        }
        "aarch64" => features.len() == 2,
        _ => features.is_empty(),
    }
}

/// Reconstruct eligibility for the locked sha2 0.10.9 default backend.
/// Kernel flags and runtime detection can differ. Neither proves dispatch.
fn dispatch(m: &ModuleResult, arch: &str) -> bool {
    let Some(features) = m.context.get("isa_dispatch").and_then(Value::as_object) else {
        return false;
    };
    let flag = |key: &str| features.get(key).and_then(Value::as_bool);
    let eligible = match arch {
        "x86_64" => {
            let required = ["sha", "sse2", "ssse3", "sse4.1"];
            if required.iter().any(|key| flag(key).is_none()) {
                return false;
            }
            required.iter().all(|key| flag(key) == Some(true))
        }
        "aarch64" => {
            if flag("sha2").is_none() {
                return false;
            }
            // The bundled dependency lacks the optional ARM assembly feature.
            false
        }
        _ => return features.is_empty(),
    };
    flag("sha256_acceleration_eligible") == Some(eligible)
}
