//! Arithmetic readback shared by the terminal and saved review. Recompute
//! with the original model after authenticating both files. The projection
//! never carries labels from a bundle, process output or host inventory.

use darcbench_protocol::{Profile, ResultState, RunId, RunState};
use darcbench_report::{
    event_log::VerifiedSummary, score_notes, AuthenticatedBundle, Bundle, EvidenceCounts,
    RunConditions,
};
use darcbench_scoring::{model::breakdown::Availability, ScoreBreakdown, ScoringModel};
use std::io::{self, BufRead, Write};

mod sheet;

#[derive(serde::Serialize)]
pub(crate) struct Score<'a> {
    schema: &'static str,
    run_id: &'a RunId,
    profile: Profile,
    state: RunState,
    conditions: RunConditions,
    local_verdict: ResultState,
    bundle_digest: String,
    events: usize,
    telemetry_recomputed: bool,
    evidence: EvidenceCounts,
    breakdown: ScoreBreakdown,
    #[serde(skip)]
    bundle: &'a Bundle,
    #[serde(skip)]
    log: VerifiedSummary,
}

#[derive(Debug)]
pub(crate) enum Error {
    Recording,
    Changed,
    Invalid,
    Unsupported,
}

impl Error {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::Recording => "Cannot reproduce this recording. Check the bundle and event log.",
            Self::Changed => "The recording has changed. Reopen the saved result.",
            Self::Invalid => "Interrupted or invalid run. See the summary for a diagnosis.",
            Self::Unsupported => "Cannot reproduce all inputs under the recorded model.",
        }
    }
}

pub(crate) fn read<'a>(
    b: &'a AuthenticatedBundle,
    events: impl BufRead,
    expected_digest: Option<&str>,
) -> Result<Score<'a>, Error> {
    let (check, log) = b.verify_recording(events);
    let log = log.map_err(|_| Error::Recording)?;
    let evidence = check.evidence.map_err(|_| Error::Recording)?;
    if check.signature_valid != Some(true)
        || check.score_card != Some(Ok(()))
        || check.recomputation_matched != Some(true)
    {
        return Err(Error::Recording);
    }
    if expected_digest.is_some_and(|d| d != log.bundle_digest) {
        return Err(Error::Changed);
    }
    if check.verdict.state == ResultState::Invalid || b.run.state != RunState::Completed {
        return Err(Error::Invalid);
    }
    let breakdown = ScoringModel::for_version(&b.scores.scoring_model)
        .and_then(|model| model.breakdown(b.run.profile, &b.modules))
        .ok_or(Error::Unsupported)?;
    Ok(Score {
        schema: "darcbench.score-breakdown/1",
        run_id: &b.run.run_id,
        profile: b.run.profile,
        state: b.run.state,
        conditions: b.run.conditions(),
        local_verdict: check.verdict.state,
        bundle_digest: log.bundle_digest.clone(),
        events: log.events,
        telemetry_recomputed: log.telemetry_recomputed,
        evidence,
        breakdown,
        bundle: b,
        log,
    })
}

impl Score<'_> {
    pub(super) fn print(&self, out: &mut impl Write, json: bool) -> io::Result<()> {
        if json {
            return crate::write_json_line(out, self, false);
        }
        super::heading(
            out,
            self.bundle,
            self.local_verdict,
            self.evidence,
            &self.log,
        )?;
        let d = &self.breakdown;
        let kind = if d.uncalibrated {
            "Uncalibrated"
        } else {
            "Local"
        };
        writeln!(
            out,
            "\n{kind}   {}   cycle {}",
            d.scoring_model, d.scored_cycle
        )?;
        writeln!(
            out,
            "Reference      {} = {}",
            d.reference_profile, d.reference_anchor
        )?;
        writeln!(
            out,
            "Coverage       {}",
            score_notes::coverage(&self.bundle.scores)
        )?;
        if !d.missing_required_categories.is_empty() {
            let missing: Vec<_> = d
                .missing_required_categories
                .iter()
                .map(|k| k.key())
                .collect();
            writeln!(out, "Missing        {}", missing.join(", "))?;
        }
        adjustments(out, d)?;
        inputs(out, d)?;
        applications(out, d)?;
        writeln!(out, "\nUse --json for exact values.")?;
        writeln!(
            out,
            "Inspect repetitions with --samples MODULE/METRIC --cycle {}.",
            d.scored_cycle
        )
    }
}

// Keep very small positive inputs distinct from zero. Limit the width for
// valid high-dynamic-range legacy records as well as ordinary observations.
fn compact(value: f64) -> String {
    if value == 0.0 || (0.01..10_000.0).contains(&value) {
        format!("{value:.2}")
    } else {
        format!("{value:.2e}")
    }
}

fn percentage(value: f64) -> String {
    if value > f64::MAX / 100.0 {
        return format!("{value:.2e}x");
    }
    format!("{}%", compact(value * 100.0))
}

fn adjustments(out: &mut impl Write, d: &ScoreBreakdown) -> io::Result<()> {
    let (Some(base), Some(uncapped), Some(total), Some(cap)) =
        (d.before_stability, d.uncapped_total, d.total, &d.cap)
    else {
        return writeln!(out, "Total          unavailable. No contributing category.");
    };
    let s = &d.stability;
    writeln!(out, "Geometric mean {}", compact(base))?;
    if let Some(cv) = s.median_cv {
        writeln!(
            out,
            "Stability      median CV {} over {} inputs   factor {:.4}",
            percentage(cv),
            s.cv_count,
            s.multiplier
        )?;
        writeln!(
            out,
            "               maximum penalty {} at CV {} or above",
            percentage(s.penalty_span),
            percentage(s.cv_ceiling)
        )?;
    } else {
        writeln!(
            out,
            "Stability      no measured CV   default factor {:.4}",
            s.multiplier
        )?;
    }
    writeln!(out, "After stability {}", compact(uncapped))?;
    writeln!(
        out,
        "Weak-link cap  {} {} x {} = {}   {}",
        cap.category.key(),
        compact(cap.score),
        cap.factor,
        compact(cap.limit),
        if cap.applied { "applied" } else { "inactive" }
    )?;
    writeln!(out, "Total          {}", compact(total))
}

fn inputs(out: &mut impl Write, d: &ScoreBreakdown) -> io::Result<()> {
    if !d.categories.is_empty() {
        writeln!(
            out,
            "\nRatios above 1 beat the reference, including for latency."
        )?;
        writeln!(
            out,
            "Group and Mean show weights within the category and in the geometric mean."
        )?;
        writeln!(
            out,
            "Weights apply before stability and capping. Each weight is an exponent."
        )?;
        writeln!(
            out,
            "D marks degraded modules. S marks summary-only measurements."
        )?;
    }
    for group in &d.categories {
        write!(out, "\n{}   {}", group.category.key(), compact(group.score))?;
        if group.nominal_weight == 0.0 {
            writeln!(out, "   diagnostic only, excluded from total, CV and cap")?;
        } else {
            writeln!(
                out,
                "   nominal {}   mean weight {}",
                percentage(group.nominal_weight),
                percentage(group.mean_weight)
            )?;
        }
        writeln!(
            out,
            "   {:41} {:>9} {:>7} {:>7} {:>9}",
            "Metric", "Ratio", "Group", "Mean", "CV"
        )?;
        for m in &group.metrics {
            writeln!(
                out,
                "{}{} {:41} {:>9} {:>7} {:>7} {:>9}",
                if m.degraded { 'D' } else { ' ' },
                if m.summary_only { 'S' } else { ' ' },
                m.key,
                compact(m.ratio),
                percentage(m.category_share),
                percentage(m.mean_weight),
                m.cv.map_or_else(|| "-".into(), percentage)
            )?;
        }
    }
    if d.unreferenced != 0 {
        writeln!(
            out,
            "\nWithout a usable reference ratio   {}",
            d.unreferenced
        )?;
        for m in &d.stability.stability_only {
            writeln!(out, "CV only   {}   {}", m.key, percentage(m.cv))?;
        }
    }
    Ok(())
}

fn applications(out: &mut impl Write, d: &ScoreBreakdown) -> io::Result<()> {
    writeln!(out, "\nApplication scores are separate from Total.")?;
    if d.applications.first().is_some_and(|a| a.direct_modules) {
        writeln!(
            out,
            "Each required module must have a complete measurement."
        )?;
    } else {
        writeln!(
            out,
            "This historical model requires at least 60% of the category weights."
        )?;
    }
    for a in &d.applications {
        writeln!(
            out,
            "{:<24} {}",
            a.key.label(),
            a.score.map_or_else(|| "withheld".into(), compact)
        )?;
        for input in &a.inputs {
            if let (Some(weight), Some(ratio)) = (input.mean_weight, input.ratio) {
                writeln!(
                    out,
                    "   {:<21} ratio {:>9}   weight {:>7}",
                    input.source,
                    compact(ratio),
                    percentage(weight)
                )?;
            } else if input.availability != Availability::Ready {
                writeln!(out, "   {:<21} {:?}", input.source, input.availability)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn keep_tiny_ratios_distinct_from_zero_and_avoid_percentage_overflow() {
        assert_eq!(compact(0.0), "0.00");
        assert_eq!(compact(1.251), "1.25");
        assert_eq!(percentage(0.0), "0.00%");
        assert_eq!(percentage(0.025), "2.50%");
        for value in [f64::from_bits(1), 0.00000001, 1e150, f64::MAX] {
            for text in [compact(value), percentage(value)] {
                assert!(!text.contains("inf") && !text.starts_with("0.00"));
                assert!(text.len() <= 10);
            }
        }
    }

    #[test]
    fn all_historical_anchors_fit_the_terminal_and_no_data_gives_no_total() {
        let original: Bundle = serde_json::from_str(include_str!(
            "../../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        for model in darcbench_scoring::KNOWN_MODELS {
            let m = ScoringModel::for_version(model).unwrap();
            for key in m.reference.points.keys() {
                assert!(key.len() <= 41 && key.bytes().all(|v| v.is_ascii_graphic()));
            }
            for modules in [&original.modules[..], &[][..]] {
                let data = m.breakdown(original.run.profile, modules).unwrap();
                let mut out = vec![];
                adjustments(&mut out, &data).unwrap();
                inputs(&mut out, &data).unwrap();
                applications(&mut out, &data).unwrap();
                let text = String::from_utf8(out).unwrap();
                assert!(text.lines().all(|l| l.len() <= 80));
                assert_eq!(
                    text.contains("Total          unavailable"),
                    modules.is_empty()
                );
                assert_eq!(text.contains("Weak-link cap"), !modules.is_empty());
                assert_eq!(
                    text.contains("historical model"),
                    *model != darcbench_scoring::SCORING_MODEL_VERSION
                );
            }
        }
    }
}
