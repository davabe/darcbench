//! Compact standalone HTML from the same replay as `report --score`.
//! Keep page length independent of cycles, event count and free text.

use super::{compact, percentage, Score};
use darcbench_report::html::escape;
use darcbench_scoring::{CategoryKey, ScoreBreakdown};

const STYLE: &str = include_str!("sheet.css");

fn points(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), compact)
}

impl Score<'_> {
    /// Compose the page only after checking both recording files. Omit
    /// names, paths, timestamps, the run ID and unbounded recorded text.
    /// The digest lets the reader match this unsigned sheet to the files.
    pub(crate) fn sheet(&self) -> String {
        let d = &self.breakdown;
        let mut html = format!(
            r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<title>DARCBench score sheet</title><style>{STYLE}</style></head>
<body><main>
<header><p class="brand">DARC<span>//</span>BENCH</p><h1>Score sheet</h1></header>
<div class="meta"><span>Profile <b>{}</b></span><span>Workload <b>{}</b></span>
<span>Elapsed <b>{}.{:03} s</b></span><span>Scored cycle <b>{}</b></span>
<span>Local verdict <b>{:?}</b></span></div>"#,
            self.profile.as_str(),
            self.conditions
                .workload_profile
                .map_or("Unrecorded", darcbench_protocol::Profile::as_str),
            self.conditions.duration_ms / 1000,
            self.conditions.duration_ms % 1000,
            d.scored_cycle,
            self.local_verdict,
        );
        let scope = match (d.total, d.total_is_standard) {
            (None, _) => "Total unavailable",
            (Some(_), true) => "Standard total",
            (Some(_), false) => "Non-standard total",
        };
        let caution = if d.uncalibrated {
            "Uncalibrated. Use for diagnosis only."
        } else {
            "Check the reference before comparing."
        };
        let required = CategoryKey::required_for_standard_total();
        let present = required
            .iter()
            .filter(|&&k| d.categories.iter().any(|g| g.category == k))
            .count();
        let coverage = format!("Standard categories {present}/{}", required.len());
        html.push_str(&format!(
            r#"<section class="hero" aria-label="Total score">
<div><h2>{scope}</h2><strong class="total">{}</strong><p>{coverage}</p></div>
<div><p class="caution">{caution}</p>
<p>Model <b>{}</b> · Reference <b>{} = {}</b></p>
<p>Only compare matching workloads, conditions and score models.</p></div></section>"#,
            points(d.total),
            escape(&d.scoring_model),
            escape(&d.reference_profile),
            d.reference_anchor
        ));
        if self.conditions.cycle_target_minutes.is_some() || self.bundle.scores.sustained.is_some()
        {
            // Keep the same coverage rules as the full report. In particular,
            // successful survivors cannot stand in for missing window samples.
            let summary = darcbench_report::performance_diagnostics(self.bundle);
            let complete = summary
                .cycles
                .iter()
                .filter(|c| c.complete_for_retention)
                .count();
            let retention = summary
                .aggregate_retention
                .map_or_else(|| "unavailable".into(), percentage);
            html.push_str(&format!(
                r#"<p class="windows">Complete cycles <b>{complete} of {}</b> &middot; Closing vs opening performance <b>{retention}</b></p>"#,
                summary.observed_cycles
            ));
        }
        html.push_str(r#"<div class="columns"><section><h2>Category scores</h2>"#);
        categories(&mut html, d);
        html.push_str("</section><section><h2>How the total was calculated</h2>");
        calculation(&mut html, d);
        html.push_str("</section></div>");
        let e = self.evidence;
        let degraded = d
            .categories
            .iter()
            .flat_map(|g| &g.metrics)
            .filter(|m| m.degraded)
            .count();
        let warnings: usize = self.bundle.modules.iter().map(|m| m.warnings.len()).sum();
        let coverage = if e.comparison_facts_checked() {
            "Checked"
        } else {
            "Limited"
        };
        let telemetry = if self.telemetry_recomputed {
            "Recomputed"
        } else {
            "As recorded"
        };
        let stopped = if self.conditions.stop_notice.is_some() {
            "Yes"
        } else {
            "No"
        };
        html.push_str(r#"<div class="columns"><section><h2>Application scores</h2>"#);
        applications(&mut html, d);
        html.push_str(&format!(
            r#"</section><section><h2>Recording checks</h2>
<dl><div><dt>Events verified</dt><dd>{}</dd></div>
<div><dt>Metrics with samples / summary only</dt><dd>{} / {}</dd></div>
<div><dt>Incomplete / unattempted modules</dt><dd>{} / {}</dd></div>
<div><dt>Guard limitations / early stop</dt><dd>{} / {stopped}</dd></div>
<div><dt>Module warnings / degraded inputs</dt><dd>{warnings} / {degraded}</dd></div>
<div><dt>Comparison facts</dt><dd>{coverage}</dd></div>
<div><dt>Telemetry</dt><dd>{telemetry}</dd></div></dl>
<p class="hint">Counts cover all cycles except degraded inputs, which count metrics in the scored cycle.</p>
</section></div>"#,
            self.events, e.sampled_metrics, e.summary_only_metrics, e.incomplete_modules,
            e.unattempted_modules, self.conditions.guard_messages
        ));
        if warnings > 0
            || degraded > 0
            || self.conditions.guard_messages > 0
            || self.conditions.stop_notice.is_some()
            || !e.comparison_facts_checked()
        {
            html.push_str(r#"<p class="alert">Review the full report for warnings and coverage limits before using these figures.</p>"#);
        }
        html.push_str(&format!(
            r#"<footer><p><b>Signature and events checked locally. Score card reproduced.</b>
This unsigned sheet cannot establish who ran the test or certify the hardware.</p>
<p class="digest">Bundle digest <code>{}</code></p></footer>
</main></body></html>
"#,
            escape(&self.bundle_digest)
        ));
        html
    }
}

fn categories(html: &mut String, d: &ScoreBreakdown) {
    html.push_str(
        r#"<table aria-label="Category scores"><thead><tr><th scope="col">Category</th>
<th scope="col">Inputs</th><th scope="col">Weight</th><th scope="col">Score</th>
</tr></thead><tbody>"#,
    );
    for key in CategoryKey::ALL {
        let label = key.label().trim_end_matches(" Score");
        html.push_str(&format!(r#"<tr><th scope="row">{label}</th>"#));
        if let Some(g) = d.categories.iter().find(|row| row.category == key) {
            let share = g.mean_weight * 100.0;
            html.push_str(&format!(
                r#"<td>{}</td><td><span class="meter" aria-hidden="true"><i style="width:{share:.3}%"></i></span>{}</td><td>{}</td>"#,
                g.metrics.len(), percentage(g.mean_weight), compact(g.score)
            ));
        } else {
            html.push_str(r#"<td colspan="3" class="missing">Unavailable</td>"#);
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table>");
    html.push_str(&format!(
        r#"<p class="hint">Weight is the share of the geometric mean. Measurements without a reference ratio &middot; {}</p>"#,
        d.unreferenced
    ));
}

fn calculation(html: &mut String, d: &ScoreBreakdown) {
    let s = &d.stability;
    let cv = s.median_cv.map_or_else(|| "Unavailable".into(), percentage);
    let factor = if s.median_cv.is_some() {
        "Stability factor"
    } else {
        "Default factor"
    };
    let (label, cap) = match &d.cap {
        Some(c) => (c.category.key(), compact(c.limit)),
        None => ("unavailable", "—".into()),
    };
    let note = if let Some(c) = &d.cap {
        if c.applied {
            "The weakest contributing category limited the total."
        } else {
            "The adjusted total stayed within the weak-link cap."
        }
    } else {
        "No category contributed to a total."
    };
    html.push_str(&format!(
        r#"<dl>
<div><dt>Weighted geometric mean</dt><dd>{}</dd></div>
<div><dt>CV observations</dt><dd>{}</dd></div>
<div><dt>Median CV</dt><dd>{cv}</dd></div>
<div><dt>{factor}</dt><dd>× {:.4}</dd></div>
<div><dt>Before cap</dt><dd>{}</dd></div>
<div><dt>Cap · {label}</dt><dd>{cap}</dd></div>
<div><dt>Total</dt><dd>{}</dd></div></dl>
<p class="hint">{note} Values are rounded for display.</p>"#,
        points(d.before_stability),
        s.cv_count,
        s.multiplier,
        points(d.uncapped_total),
        points(d.total)
    ));
}

fn applications(html: &mut String, d: &ScoreBreakdown) {
    if d.applications.is_empty() {
        html.push_str("<p>This model has no application scores.</p>");
        return;
    }
    html.push_str("<dl>");
    for app in &d.applications {
        html.push_str(&format!(
            "<div><dt>{}</dt><dd>{}</dd></div>",
            app.key.label(),
            points(app.score)
        ));
    }
    let note = if d.applications[0].direct_modules {
        "These scores require specific measured modules."
    } else {
        "This historical model used category scores."
    };
    html.push_str(&format!(
        r#"</dl><p class="hint">{note} A dash means insufficient evidence.</p>"#
    ));
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::{Bundle, ResultState, RunState, Score, ScoringModel, VerifiedSummary};
    use crate::summary::tests::historical;
    use darcbench_scoring::KNOWN_MODELS;

    // These are projection tests. The CLI and HTTP tests use signed files.
    fn view<'a>(b: &'a Bundle, model: &str) -> Score<'a> {
        let digest = format!("sha256:{}", "a".repeat(64));
        Score {
            schema: "darcbench.score-breakdown/1",
            run_id: &b.run.run_id,
            profile: b.run.profile,
            state: RunState::Completed,
            conditions: b.run.conditions(),
            local_verdict: ResultState::Custom,
            bundle_digest: digest.clone(),
            events: 123,
            telemetry_recomputed: true,
            evidence: Default::default(),
            breakdown: ScoringModel::for_version(model)
                .unwrap()
                .breakdown(b.run.profile, &b.modules)
                .unwrap(),
            bundle: b,
            log: VerifiedSummary {
                events: 123,
                telemetry_recomputed: true,
                bundle_digest: digest,
                agent_rss_by_cycle: vec![],
                interrupted_streams: vec![],
            },
        }
    }

    #[test]
    fn all_models_keep_the_digest_and_omit_free_text_and_identifiers() {
        let mut b = historical();
        let private = "<script>PRIVATE</script> /home/user".repeat(2048);
        b.run.guards_not_enforced = vec![private.clone()];
        b.run.stopped_because = Some(private.clone());
        b.modules[0]
            .warnings
            .push(darcbench_protocol::metrics::Warning {
                code: darcbench_protocol::metrics::WarningCode::HighVariance,
                message: private,
                metric_key: None,
            });
        for model in KNOWN_MODELS {
            let data = view(&b, model);
            let html = data.sheet();
            assert!(html.starts_with("<!doctype html>") && html.len() < 16 * 1024);
            assert!(html.contains(model) && html.contains("Uncalibrated"));
            assert!(html.contains(&data.bundle_digest) && !html.contains(data.run_id.as_str()));
            assert!(html.contains("1 / Yes") && html.contains("Review the full report"));
            assert!(html.contains("default-src 'none'"));
            for marker in ["<script", "PRIVATE", "/home/", "href=", "src=", "url("] {
                assert!(!html.contains(marker), "{marker}");
            }
        }
    }

    #[test]
    fn distinguish_missing_totals_and_windows_from_zero_performance() {
        let mut b = historical();
        b.modules.clear();
        b.run.cycle_target_minutes = Some(120);
        let mut data = view(&b, KNOWN_MODELS[0]);
        data.telemetry_recomputed = false;
        let html = data.sheet();
        assert!(html.contains("Total unavailable") && html.contains("Default factor"));
        assert!(html.contains("Closing vs opening performance <b>unavailable</b>"));
        assert!(html.contains("As recorded"));
        assert!(html.contains("No category contributed"));
        assert!(!html.contains("NaN") && !html.contains("inf%"));
        assert_eq!(super::points(None), "—");
        assert_eq!(super::points(Some(0.0)), "0.00");
        assert!(super::points(Some(f64::MAX)).len() < 12);
    }
}
