//! One batch job. No filesystem or network access, no authority to publish.

use darcbench_protocol::{stats::summarize, ResultState, RunId};
use darcbench_report::{verify_offline, Bundle};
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
    InconsistentMetric {
        module_index: usize,
        metric_index: usize,
    },
}

#[derive(Debug, Serialize)]
/// Both score cards travel together to preserve the original claim.
pub struct Rescored {
    run_id: RunId,
    started_at: String,
    bundle_digest: String,
    validator_version: String,
    source_state: ResultState,
    sampled_metrics: usize,
    summary_only_metrics: usize,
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
    match checked.recomputation_matched {
        None => return Err(Rejection::UnsupportedSourceModel),
        Some(false) => {
            return Err(Rejection::ScoreMismatch {
                field: checked.mismatch_field,
            })
        }
        Some(true) => {}
    }
    if checked.verdict.state == ResultState::Invalid {
        return Err(Rejection::InvalidRun);
    }

    let mut sampled_metrics = 0;
    let mut summary_only_metrics = 0;
    for (module_index, module) in bundle.modules.iter().enumerate() {
        for (metric_index, metric) in module.metrics.iter().enumerate() {
            let mismatch = Rejection::InconsistentMetric {
                module_index,
                metric_index,
            };
            if metric.summary.n == 0 || metric.value != metric.summary.median {
                return Err(mismatch);
            }
            // Some producers (e.g. storage p99) only retained a summary.
            // Never describe those metrics as checked against repetitions.
            if metric.samples.is_empty() {
                summary_only_metrics += 1;
                continue;
            }
            // These workloads record failed attempts as zero but summarise
            // only successful attempts. Warm-ups never count, outliers do.
            let positive_only = matches!(
                module.module.id.as_str(),
                "network.transfer" | "web.static" | "php.runtime" | "node.runtime"
            );
            let values: Vec<_> = metric
                .samples
                .iter()
                .filter(|s| !s.warmup && (!positive_only || s.value > 0.0))
                .map(|s| s.value)
                .collect();
            let Some(mut summary) = summarize(&values) else {
                return Err(mismatch);
            };
            // Preserve compatibility with signed bundles predating MAD.
            if metric.summary.mad.is_none() {
                summary.mad = None;
            }
            if summary != metric.summary {
                return Err(mismatch);
            }
            sampled_metrics += 1;
        }
    }

    Ok(Rescored {
        bundle_digest: bundle.digest().map_err(|_| Rejection::Malformed)?,
        run_id: bundle.run.run_id,
        started_at: bundle.run.started_at.to_rfc3339(),
        source_state: checked.verdict.state,
        validator_version: checked.verdict.validator_version,
        sampled_metrics,
        summary_only_metrics,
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
    fn signed_samples_must_back_their_summary() {
        let mut bundle = fixture();
        for sample in &mut bundle.modules[0].metrics[0].samples {
            sample.value *= 2.0;
        }
        assert!(matches!(
            signed(bundle),
            Err(Rejection::InconsistentMetric {
                module_index: 0,
                metric_index: 0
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
