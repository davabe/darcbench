//! Verify the signed service windows independently of the container client.
//! The original kernel state is available only to the producer.

use darcbench_inventory::{ContainerCounters, ContainerLimits};
use darcbench_protocol::{metrics::WarningCode, ModuleResult};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sandbox {
    engine: String,
    version: String,
    limits: ContainerLimits,
}

impl Sandbox {
    fn valid(&self) -> bool {
        const GIB: u64 = 1 << 30;
        matches!(self.engine.as_str(), "docker" | "podman")
            && !self.version.trim().is_empty()
            && matches!(
                self.limits,
                ContainerLimits::V2 {
                    memory_bytes: GIB,
                    swap_bytes: 0,
                    pids: 512,
                } | ContainerLimits::V1 {
                    memory_bytes: GIB,
                    memory_and_swap_bytes: GIB,
                    pids: 512,
                }
            )
    }
}

fn counters(value: &Value) -> Option<ContainerCounters> {
    let result = ContainerCounters::deserialize(value).ok()?;
    // The producer records unavailable counters as explicit nulls.
    (serde_json::to_value(result).ok()? == *value).then_some(result)
}

fn window_valid(window: &Value, module: &ModuleResult, role: &str) -> bool {
    if window
        .as_object()
        .is_none_or(|object| object.len() != 3 || !object.contains_key("after"))
        || window["interval_us"]
            .as_u64()
            .is_none_or(|us| us == 0 || us as f64 > (module.duration_ms + 1.0) * 1_000.0)
    {
        return false;
    }
    let warned = module.warnings.iter().any(|w| {
        w.code == WarningCode::ValidationFailed
            && w.metric_key.is_none()
            && w.message
                .starts_with(&format!("{role} cgroup observation failed. "))
    });
    let Some(start) = counters(&window["before"]) else {
        return false;
    };
    if window["after"].is_null() {
        return warned;
    }
    let Some(end) = counters(&window["after"]) else {
        return false;
    };
    let cumulative = [
        (start.cpu_usage_us, end.cpu_usage_us),
        (start.cpu_throttled_us, end.cpu_throttled_us),
        (start.cpu_throttled_periods, end.cpu_throttled_periods),
        (start.memory_max_events, end.memory_max_events),
        (start.oom_kills, end.oom_kills),
        (start.pids_max_events, end.pids_max_events),
    ];
    let problem = cumulative.into_iter().any(|pair| match pair {
        (Some(a), Some(b)) => a > b,
        (None, None) => false,
        _ => true,
    }) || [start, end]
        .iter()
        .any(|c| c.oom_kills.unwrap_or(0) != 0 || c.pids_max_events.unwrap_or(0) != 0);
    warned == problem
}

pub(super) fn consistent(module: &ModuleResult) -> bool {
    let roles: &[&str] = match (module.module.id.as_str(), module.module.version.as_str()) {
        ("database.cache", "2.1.0" | "2.2.0") => &["valkey"],
        ("database.oltp", "2.1.0") => &["postgres"],
        ("wordpress.site", "1.1.0" | "2.0.0" | "2.0.1") => &["mariadb", "wordpress"],
        ("deployment.container", "2.0.0" | "2.0.1" | "3.0.0" | "3.1.0") => &[],
        _ => return true,
    };
    let services = module.context.get("service_cgroups");
    let Some(raw) = module.context.get("sandbox") else {
        // Building a scratch image can succeed even if the local startup
        // image is unavailable or the probe refuses the startup phases.
        return roles.is_empty()
            && services.is_none()
            && module.metric("startup.cold").is_none()
            && module.metric("health.to_serving").is_none();
    };
    if !Sandbox::deserialize(raw).is_ok_and(|s| s.valid()) {
        return false;
    }
    if roles.is_empty() {
        return services.is_none();
    }
    services.and_then(Value::as_object).is_some_and(|entries| {
        entries.len() == roles.len()
            && roles.iter().all(|role| {
                entries
                    .get(*role)
                    .is_some_and(|window| window_valid(window, module, role))
            })
    })
}
