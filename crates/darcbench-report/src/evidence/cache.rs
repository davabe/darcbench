//! Reconcile the serial Valkey client invocations with server counters and
//! the separate monotonic service window. The raw client rate is rounded.

use super::contracts::withheld;
use darcbench_protocol::{
    cache::{rate_fits_clock, CacheTrace, OperationCounts},
    metrics::ModuleStatus,
    ModuleResult,
};
use serde::Deserialize;
use serde_json::Value;

const PHASES: [&str; 4] = [
    "get.throughput",
    "pipelined.throughput",
    "set.throughput",
    "incr.throughput",
];
const MEAN: &str = "roundtrip.unloaded_mean";
const MAX: &str = "roundtrip.unloaded_max";

fn decode(raw: &Value) -> Option<CacheTrace> {
    if raw.get("phases")?.as_array()?.len() > PHASES.len() {
        return None;
    }
    let trace = CacheTrace::deserialize(raw).ok()?;
    (serde_json::to_value(&trace).ok()? == *raw).then_some(trace)
}

fn correct_phase(index: usize, previous: OperationCounts, current: OperationCounts) -> bool {
    let calls = [
        current.get.checked_sub(previous.get),
        current.set.checked_sub(previous.set),
        current.incr.checked_sub(previous.incr),
    ];
    let expected = match index {
        0 | 1 => [Some(100_000), Some(0), Some(0)],
        2 => [Some(0), Some(100_000), Some(0)],
        3 => [Some(0), Some(0), Some(100_000)],
        _ => return false,
    };
    calls == expected
        && current.failed == previous.failed
        && current.rejected == previous.rejected
        && current.hits >= previous.hits
        && current.misses >= previous.misses
        && (index >= 2
            || (current.hits - previous.hits == 100_000 && current.misses == previous.misses))
}

fn recorded(module: &ModuleResult, key: &str, value: Option<f64>) -> bool {
    module.metric(key).map(|m| m.value) == value
        && withheld(module, key) == value.is_none_or(|v| v == 0.0)
}

pub(super) fn consistent(module: &ModuleResult) -> bool {
    let interrupted = matches!(
        module.status,
        ModuleStatus::Failed | ModuleStatus::Cancelled
    );
    let raw = module.context.get("cache_trace");
    if module.status == ModuleStatus::Skipped || (interrupted && raw.is_none()) {
        return raw.is_none() && module.metrics.is_empty();
    }
    let Some(trace) = raw.and_then(decode) else {
        return false;
    };
    let mut elapsed_ns = 0u128;
    for phase in &trace.phases {
        elapsed_ns += u128::from(phase.elapsed_ns);
    }
    if let Some(probe) = trace.probe {
        if trace.phases.len() != PHASES.len() {
            return false;
        }
        elapsed_ns += u128::from(probe.elapsed_ns);
    }
    if !module.duration_ms.is_finite()
        || module.duration_ms < 0.0
        || elapsed_ns as f64 > module.duration_ms * 1e6 + 1.0
    {
        return false;
    }
    // Inconsistent client output can itself be the reason the attempt
    // stopped. Preserve that prefix as diagnostics with no scored metrics.
    if interrupted {
        return module.metrics.is_empty() && (trace.phases.is_empty() || trace.initial.is_some());
    }
    let (Some(mut previous), Some(probe)) = (trace.initial, trace.probe) else {
        return false;
    };
    let Some(service_us) = module
        .context
        .get("service_cgroups")
        .and_then(|v| v["valkey"]["interval_us"].as_u64())
    else {
        return false;
    };
    if elapsed_ns / 1000 > u128::from(service_us) || !probe.fits_clock() {
        return false;
    }
    for (i, (window, key)) in trace.phases.iter().zip(PHASES).enumerate() {
        let rate = window.reported_ops_per_second;
        if window.elapsed_ns == 0
            || !correct_phase(i, previous, window.after)
            || !recorded(module, key, rate)
            || rate.is_some_and(|r| !rate_fits_clock(r, window.elapsed_ns))
        {
            return false;
        }
        previous = window.after;
    }
    let count = module
        .context
        .get("roundtrip_probe_samples")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok());
    match probe.reported {
        Some(p) => {
            count == Some(p.samples)
                && recorded(module, MEAN, Some(p.mean_ms))
                && recorded(module, MAX, Some(p.max_ms as f64))
        }
        None => count == Some(0) && recorded(module, MEAN, None) && module.metric(MAX).is_none(),
    }
}
