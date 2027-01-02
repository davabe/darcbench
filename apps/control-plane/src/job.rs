//! One batch job. No filesystem or network access, no authority to publish.

use darcbench_protocol::{ResultState, RunId};
use darcbench_report::{verify_offline, Bundle, EvidenceCounts};
use darcbench_scoring::{ScoreCard, ScoringModel};
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
/// Machine-readable failure without paths or raw bundle contents.
pub enum Rejection {
    Unreadable,
    TooLarge,
    Malformed,
    InvalidSignature,
    UnsupportedSourceModel,
    ScoreMismatch {
        field: Option<String>,
    },
    InvalidRun,
    InconsistentEvidence {
        field: &'static str,
    },
    InconsistentMetric {
        module_index: usize,
        metric_index: usize,
        field: &'static str,
    },
}

#[derive(Debug, Serialize)]
/// Both score cards travel together to preserve the original claim.
pub struct Rescored {
    run_id: RunId,
    started_at: String,
    bundle_digest: String,
    validator_version: String,
    /// The upload protocol does not carry the external NDJSON event stream.
    verification_scope: &'static str,
    source_state: ResultState,
    #[serde(flatten)]
    evidence: EvidenceCounts,
    original: ScoreCard,
    rescored: ScoreCard,
}

/// Validate the source model before deriving a separate target card.
pub fn rescore(bundle: Bundle, target: &ScoringModel) -> Result<Rescored, Rejection> {
    // Verification must resolve the ORIGINAL model first. Replacing the card
    // before checking it would erase evidence of an inconsistent signed score.
    let checked = verify_offline(&bundle);
    if checked.signature_valid != Some(true) {
        return Err(Rejection::InvalidSignature);
    }
    let matched = checked
        .recomputation_matched
        .ok_or(Rejection::UnsupportedSourceModel)?;
    let evidence = checked.evidence.map_err(|issue| {
        if issue.is_global() {
            Rejection::InconsistentEvidence { field: issue.field }
        } else {
            Rejection::InconsistentMetric {
                module_index: issue.module_index,
                metric_index: issue.metric_index,
                field: issue.field,
            }
        }
    })?;
    if !matched {
        return Err(Rejection::ScoreMismatch {
            field: checked.mismatch_field,
        });
    }
    if checked.verdict.state == ResultState::Invalid {
        return Err(Rejection::InvalidRun);
    }

    Ok(Rescored {
        bundle_digest: bundle.digest().map_err(|_| Rejection::Malformed)?,
        run_id: bundle.run.run_id,
        started_at: bundle.run.started_at.to_rfc3339(),
        source_state: checked.verdict.state,
        validator_version: checked.verdict.validator_version,
        verification_scope: "bundle_only",
        evidence,
        original: bundle.scores,
        rescored: target.score_run(bundle.run.profile, &bundle.modules),
    })
}

#[cfg(test)]
// Unexpected failure to load or sign the fixture is a test failure.
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use darcbench_report::AgentKey;

    fn fixture() -> Bundle {
        serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .expect("historical bundle")
    }

    fn signed(mut bundle: Bundle) -> Result<Rescored, Rejection> {
        bundle
            .sign(&AgentKey::generate().expect("key"))
            .expect("sign");
        rescore(bundle, &ScoringModel::current())
    }

    #[test]
    fn changing_the_card_fails_even_if_resigned() {
        let mut bundle = fixture();
        bundle.scores.total = Some(123_456.0);
        assert!(matches!(
            rescore(bundle.clone(), &ScoringModel::current()),
            Err(Rejection::InvalidSignature)
        ));
        assert!(
            matches!(signed(bundle), Err(Rejection::ScoreMismatch { field: Some(field) }) if field == "total")
        );
    }

    #[test]
    fn unknown_original_model_is_never_substituted() {
        let mut bundle = fixture();
        bundle.scores.scoring_model = "dbs/unknown".into();
        assert!(matches!(
            signed(bundle),
            Err(Rejection::UnsupportedSourceModel)
        ));
    }

    #[test]
    fn matching_scores_do_not_rescue_a_cancelled_run() {
        let mut bundle = fixture();
        bundle.run.state = darcbench_protocol::RunState::Cancelled;
        assert!(matches!(signed(bundle), Err(Rejection::InvalidRun)));
    }

    #[test]
    fn invalid_global_coverage_is_not_attributed_to_the_first_metric() {
        let mut bundle = fixture();
        bundle.telemetry.cpu_samples = Some(bundle.telemetry.samples + 1);
        assert!(matches!(
            signed(bundle),
            Err(Rejection::InconsistentEvidence { field: "telemetry" })
        ));
    }

    #[test]
    fn invalid_cpu_limits_are_reported_at_the_environment_level() {
        let mut bundle = fixture();
        bundle.environment.platform.cgroup_cpu_limit = Some(2.0);
        bundle.environment.platform.cgroup_cpu_budgets = Some(vec![]);
        assert!(matches!(
            signed(bundle),
            Err(Rejection::InconsistentEvidence {
                field: "environment.platform.cgroup_cpu_budgets"
            })
        ));
    }

    #[test]
    fn signed_samples_must_back_their_summary() {
        let mut bundle = fixture();
        for sample in &mut bundle.modules[0].metrics[0].samples {
            sample.value *= 2.0;
        }
        assert!(matches!(
            signed(bundle),
            Err(Rejection::InconsistentMetric {
                module_index: 0,
                metric_index: 0,
                field: "summary",
            })
        ));
    }

    #[test]
    fn failed_network_attempts_and_warmups_stay_out_of_the_summary() {
        let mut bundle = fixture();
        let samples = &mut bundle.modules[3]
            .metrics
            .iter_mut()
            .find(|m| m.key == "download.single")
            .expect("download")
            .samples;
        let mut attempt = samples[0].clone();
        attempt.value = 0.0;
        attempt.warmup = false;
        samples.push(attempt);
        let warmup = samples.iter_mut().find(|s| s.warmup).expect("warmup");
        warmup.value *= 100.0;
        bundle.verdict.state = ResultState::Official;
        assert_eq!(
            signed(bundle).expect("rescore").source_state,
            ResultState::Partial
        );
    }
}
