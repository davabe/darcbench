//! Optional CLI exit policy. Keep the original signed evidence and lifecycle
//! intact. Quick can legitimately be Partial and an explicit subset Custom.

use darcbench_protocol::{metrics::ModuleStatus, ResultState, RunState};
use darcbench_report::Bundle;

pub(crate) fn complete(bundle: &Bundle) -> bool {
    let width = bundle.run.modules.len();
    let count = bundle.modules.len();
    if bundle.run.state != RunState::Completed
        || bundle.verdict.state == ResultState::Invalid
        || bundle.run.stopped_because.is_some()
        || width == 0
        || count == 0
        || !count.is_multiple_of(width)
    {
        return false;
    }
    if bundle.run.cycle_target_minutes.is_some() {
        if count / width < crate::runner::MIN_ENDURANCE_CYCLES as usize {
            return false;
        }
    } else if count != width {
        return false;
    }
    bundle.modules.iter().enumerate().all(|(i, result)| {
        result.module == bundle.run.modules[i % width]
            && result.cycle as usize == i / width
            && result.status == ModuleStatus::Completed
            && result.error.is_none()
            && darcbench_modules::registry::has_complete_metrics(result)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // Use a real sampled CPU series to test the complete metric catalogue.
    // This fixture is only for exit policy, not signature verification.
    fn single() -> Bundle {
        let mut b: Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json"
        ))
        .unwrap();
        b.run.modules.truncate(1);
        b.modules.truncate(1);
        b.modules[0].status = ModuleStatus::Completed;
        b.verdict.state = ResultState::Custom;
        b
    }

    #[test]
    fn require_all_accepts_complete_custom_and_partial_results() {
        let mut b = single();
        assert!(complete(&b));
        b.verdict.state = ResultState::Partial;
        assert!(complete(&b));
        b.verdict.state = ResultState::Invalid;
        assert!(!complete(&b));
    }

    #[test]
    fn require_all_checks_each_module_and_metric() {
        let mut b = single();
        let mut php = b.modules[0].clone();
        php.module.id = darcbench_protocol::ModuleId::new("php.runtime").unwrap();
        b.run.modules.push(php.module.clone());
        assert!(!complete(&b));
        php.metrics.clear();
        b.modules.push(php);
        assert!(!complete(&b));
        b.modules[1].status = ModuleStatus::Failed;
        assert!(!complete(&b));
        let mut b = single();
        for status in [
            ModuleStatus::Degraded,
            ModuleStatus::Cancelled,
            ModuleStatus::Skipped,
            ModuleStatus::Failed,
        ] {
            b.modules[0].status = status;
            assert!(!complete(&b));
        }
        b.modules[0].status = ModuleStatus::Completed;
        b.modules[0].metrics.pop();
        assert!(!complete(&b));
    }

    #[test]
    fn require_all_checks_every_endurance_cycle() {
        let mut b = single();
        b.run.cycle_target_minutes = Some(60);
        assert!(!complete(&b));
        let mut second = b.modules[0].clone();
        second.cycle = 1;
        b.modules.push(second);
        assert!(complete(&b));
        b.modules[0].status = ModuleStatus::Degraded;
        assert!(!complete(&b));
        b.modules[0].status = ModuleStatus::Completed;
        b.run.stopped_because = Some("test".into());
        assert!(!complete(&b));
    }
}
