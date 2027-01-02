//! Optional CLI exit policies. Quick can legitimately be Partial and an
//! explicit subset Custom. Neither verdict establishes that every selected
//! module finished and supplied its entire metric catalogue.

use darcbench_protocol::{metrics::ModuleStatus, ResultState, RunState};
use darcbench_report::{Bundle, ValidationOutcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, thiserror::Error)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum Incomplete {
    #[error("run did not finish with a usable local verdict")]
    UnusableRun,
    #[error("run stopped early")]
    EarlyStop,
    #[error("expected a complete set of attempts in every cycle")]
    CycleCount,
    #[error("attempt {index} does not follow the recorded plan")]
    PlanMismatch { index: usize },
    #[error("attempt {index} has status {status:?}")]
    ModuleStatus { index: usize, status: ModuleStatus },
    #[error("attempt {index} recorded an error")]
    ModuleError { index: usize },
    #[error("attempt {index} does not match the current metric catalogue")]
    MetricCatalogue { index: usize },
    #[error("could not reproduce the complete score card from checked evidence")]
    UnconfirmedScore,
    #[error("could not check the recorded workload contract for every attempt")]
    UnconfirmedContract,
}

/// Shared by post-run admission and offline verification. The index always
/// addresses the signed modules array, including attempts in earlier cycles.
pub(crate) fn check(bundle: &Bundle) -> Result<(), Incomplete> {
    let width = bundle.run.modules.len();
    let count = bundle.modules.len();
    if bundle.run.state != RunState::Completed || bundle.verdict.state == ResultState::Invalid {
        return Err(Incomplete::UnusableRun);
    }
    if bundle.run.stopped_because.is_some() {
        return Err(Incomplete::EarlyStop);
    }
    if width == 0 || count == 0 || !count.is_multiple_of(width) {
        return Err(Incomplete::CycleCount);
    }
    let cycles = count / width;
    let enough = if bundle.run.cycle_target_minutes.is_some() {
        cycles >= crate::runner::MIN_ENDURANCE_CYCLES as usize
    } else {
        cycles == 1
    };
    if !enough {
        return Err(Incomplete::CycleCount);
    }
    for (index, result) in bundle.modules.iter().enumerate() {
        if result.module != bundle.run.modules[index % width]
            || result.cycle as usize != index / width
        {
            return Err(Incomplete::PlanMismatch { index });
        }
        if result.status != ModuleStatus::Completed {
            return Err(Incomplete::ModuleStatus {
                index,
                status: result.status,
            });
        }
        if result.error.is_some() {
            return Err(Incomplete::ModuleError { index });
        }
        if !darcbench_modules::registry::has_complete_metrics(result) {
            return Err(Incomplete::MetricCatalogue { index });
        }
    }
    Ok(())
}

/// Called only after normal verification of both files. A plausible metric
/// list alone cannot establish coverage for an unknown workload revision.
pub(crate) fn check_recording(
    bundle: &Bundle,
    outcome: &ValidationOutcome,
) -> Result<(), Incomplete> {
    check(bundle)?;
    if outcome.recomputation_matched != Some(true) {
        return Err(Incomplete::UnconfirmedScore);
    }
    if !outcome.evidence.is_ok_and(|counts| {
        counts.all_contracts_checked() && counts.contract_checked_modules == bundle.modules.len()
    }) {
        return Err(Incomplete::UnconfirmedContract);
    }
    Ok(())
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
        assert_eq!(check(&b), Ok(()));
        b.verdict.state = ResultState::Partial;
        assert_eq!(check(&b), Ok(()));
        b.verdict.state = ResultState::Invalid;
        assert!(check(&b).is_err());
    }

    #[test]
    fn require_all_checks_each_module_and_metric() {
        let mut b = single();
        let mut php = b.modules[0].clone();
        php.module.id = darcbench_protocol::ModuleId::new("php.runtime").unwrap();
        b.run.modules.push(php.module.clone());
        assert!(check(&b).is_err());
        php.metrics.clear();
        b.modules.push(php);
        assert!(check(&b).is_err());
        b.modules[1].status = ModuleStatus::Failed;
        let failure = check(&b).unwrap_err();
        assert_eq!(
            serde_json::to_value(failure).unwrap(),
            serde_json::json!({
                "reason": "module_status", "index": 1, "status": "failed"
            })
        );
        let mut b = single();
        for status in [
            ModuleStatus::Degraded,
            ModuleStatus::Cancelled,
            ModuleStatus::Skipped,
            ModuleStatus::Failed,
        ] {
            b.modules[0].status = status;
            assert_eq!(
                check(&b),
                Err(Incomplete::ModuleStatus { index: 0, status })
            );
        }
        b.modules[0].status = ModuleStatus::Completed;
        b.modules[0].metrics.pop();
        assert_eq!(check(&b), Err(Incomplete::MetricCatalogue { index: 0 }));
    }

    #[test]
    fn require_all_checks_every_endurance_cycle() {
        let mut b = single();
        b.run.cycle_target_minutes = Some(60);
        assert!(check(&b).is_err());
        let mut second = b.modules[0].clone();
        second.cycle = 1;
        b.modules.push(second);
        assert_eq!(check(&b), Ok(()));
        b.modules[0].status = ModuleStatus::Degraded;
        assert!(check(&b).is_err());
        b.modules[0].status = ModuleStatus::Completed;
        b.modules[1].cycle = 0;
        assert_eq!(check(&b), Err(Incomplete::PlanMismatch { index: 1 }));
        b.modules[1].cycle = 1;
        b.run.stopped_because = Some("test".into());
        assert_eq!(check(&b), Err(Incomplete::EarlyStop));
    }

    #[test]
    fn a_checked_recording_needs_a_matching_score_and_every_workload_contract() {
        let b = single();
        let mut verified = ValidationOutcome {
            verdict: b.verdict.clone(),
            signature_valid: Some(true),
            evidence: Ok(darcbench_report::EvidenceCounts {
                contract_checked_modules: 1,
                ..Default::default()
            }),
            score_card: Some(Ok(())),
            recomputation_matched: Some(true),
            mismatch_field: None,
        };
        assert_eq!(check_recording(&b, &verified), Ok(()));
        for matched in [None, Some(false)] {
            verified.recomputation_matched = matched;
            assert_eq!(
                check_recording(&b, &verified),
                Err(Incomplete::UnconfirmedScore)
            );
        }
        verified.recomputation_matched = Some(true);
        for (confirmed, unknown) in [(0, 0), (0, 1), (1, 1), (2, 0)] {
            verified.evidence = Ok(darcbench_report::EvidenceCounts {
                contract_checked_modules: confirmed,
                unknown_contract_modules: unknown,
                ..Default::default()
            });
            assert_eq!(
                check_recording(&b, &verified),
                Err(Incomplete::UnconfirmedContract)
            );
        }
    }

    #[test]
    fn empty_plans_extra_cycles_and_module_errors_are_incomplete() {
        let mut b = single();
        b.modules[0].error = Some("synthetic".into());
        assert_eq!(check(&b), Err(Incomplete::ModuleError { index: 0 }));
        b.modules[0].error = None;
        b.modules.push(b.modules[0].clone());
        assert_eq!(check(&b), Err(Incomplete::CycleCount));
        b.run.modules.clear();
        assert_eq!(check(&b), Err(Incomplete::CycleCount));
    }
}
