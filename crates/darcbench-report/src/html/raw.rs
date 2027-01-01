//! The report is self-contained. Keep every measurement in the document
//! while limiting how many tables need layout when a long report opens.

use darcbench_protocol::{metrics::ModuleStatus, ModuleResult};

use super::{escape, Bundle};

const CYCLES_PER_GROUP: usize = 12;

pub(super) fn range(first: u32, last: u32) -> String {
    if first == last {
        first.to_string()
    } else {
        format!("{first}–{last}")
    }
}

pub(super) fn render(html: &mut String, bundle: &Bundle) {
    html.push_str("<section><h2>Raw measurements</h2>");
    if bundle
        .modules
        .iter()
        .flat_map(|m| &m.metrics)
        .any(|m| m.summary.ci95.is_some())
    {
        html.push_str(
            r#"<p class="note">Read median intervals as descriptive ranges.
            Nominal 95% coverage for the exact interval assumes a fixed sample size
            and independent, identically distributed observations. Adaptive sampling
            can change the sample size. Older bundles used an approximation.</p>"#,
        );
    }
    let cycling = bundle.scores.sustained.is_some() || bundle.modules.iter().any(|m| m.cycle != 0);
    let mut attempts: Vec<_> = bundle.modules.iter().collect();
    attempts.sort_by_key(|m| m.cycle);
    let cycles: Vec<_> = attempts.chunk_by(|a, b| a.cycle == b.cycle).collect();
    let grouped = cycles.len() > CYCLES_PER_GROUP;
    if grouped {
        html.push_str(&format!(
            r#"<p class="note">All {} recorded cycles are included. The final group starts
            open. Expand any other groups you want to read or print. Cycle IDs can have gaps.
            Status exceptions include degraded, failed, skipped and cancelled attempts.</p>"#,
            cycles.len()
        ));
    }
    let groups = cycles.chunks(CYCLES_PER_GROUP);
    let total = groups.len();
    for (index, group) in groups.enumerate() {
        if grouped {
            summary(html, group, index + 1 == total);
        }
        for cycle in group {
            for (i, result) in cycle.iter().enumerate() {
                table(html, result, cycling, i == 0);
            }
        }
        if grouped {
            html.push_str("</details>");
        }
    }
    if bundle.modules.is_empty() {
        html.push_str("<p class=\"note\">No module produced measurements.</p>");
    }
    html.push_str("</section>");
}

fn summary(html: &mut String, group: &[&[&ModuleResult]], open: bool) {
    let first = group[0][0].cycle;
    let last = group[group.len() - 1][0].cycle;
    let label = if first == last { "Cycle" } else { "Cycles" };
    let mut measurements = 0;
    let mut exceptions = 0;
    let mut warnings = 0;
    for m in group.iter().flat_map(|c| c.iter()) {
        measurements += m.metrics.len();
        exceptions += usize::from(m.status != ModuleStatus::Completed);
        warnings += m.warnings.len();
    }
    let open = if open { " open" } else { "" };
    html.push_str(&format!(
        r#"<details class="cycle-group"{open}><summary>{label} {} · {measurements} measurements"#,
        range(first, last)
    ));
    if exceptions != 0 {
        html.push_str(&format!(" · status exceptions {exceptions}"));
    }
    if warnings != 0 {
        html.push_str(&format!(" · warnings {warnings}"));
    }
    html.push_str("</summary>");
}

fn table(html: &mut String, module: &ModuleResult, cycling: bool, first: bool) {
    let target = if cycling && first {
        format!(r#" id="cycle-{}" tabindex="-1""#, module.cycle)
    } else {
        String::new()
    };
    html.push_str(&format!(
            r#"<h3{target}>{id} <span class="ver">v{ver}{cycle}</span> <span class="badge">{status:?}</span></h3>
            <div class="scroll" role="group" tabindex="0" aria-label="Raw measurements for {id}{cycle}"><table class="metrics"><thead><tr>
            <th>Metric</th><th>Median</th><th>Unit</th><th>n</th><th>CV</th>
            <th>Min</th><th>Max</th><th>Median interval</th><th>Evidence</th></tr></thead><tbody>"#,
            id = escape(module.module.id.as_str()),
            ver = escape(&module.module.version),
            cycle = if cycling { format!(" &middot; cycle {}", module.cycle) } else { String::new() },
            status = module.status,
        ));
    for metric in &module.metrics {
        let (lo, hi) = metric.summary.ci95.unwrap_or((metric.value, metric.value));
        let [value, min, max, low, high] = crate::measurement::format_row([
            metric.value,
            metric.summary.min,
            metric.summary.max,
            lo,
            hi,
        ]);
        html.push_str(&format!(
            "<tr><td>{key}</td><td class=\"num\">{value}</td><td>{unit}</td>\
                 <td class=\"num\">{n}</td><td class=\"num\">{cv}</td>\
                 <td class=\"num\">{min}</td><td class=\"num\">{max}</td>\
                 <td class=\"num\">{ci}</td><td>{evidence}</td></tr>",
            key = escape(&metric.key),
            unit = escape(&metric.unit),
            n = metric.summary.n,
            cv = metric
                .summary
                .cv
                .map(|v| format!("{:.1}%", v * 100.0))
                .unwrap_or_else(|| "-".into()),
            ci = metric
                .summary
                .ci95
                .map(|_| format!("{low} - {high}"))
                .unwrap_or_else(|| "-".into()),
            evidence = if metric.samples.is_empty() {
                "Summary only"
            } else {
                "Samples retained"
            },
        ));
    }
    html.push_str("</tbody></table></div>");
    if !module.warnings.is_empty() {
        html.push_str("<ul class=\"warnings\">");
        for warning in &module.warnings {
            html.push_str(&format!(
                "<li><code>{:?}</code> {}</li>",
                warning.code,
                escape(&warning.message)
            ));
        }
        html.push_str("</ul>");
    }
}
