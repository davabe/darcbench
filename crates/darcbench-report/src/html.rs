//! Self-contained HTML report rendering.
//!
//! The output has no external references at all: no CDN, no webfont, no image
//! request. A report is often opened from a laptop that cannot reach the server
//! it describes, and a report that phones home would also leak the fact that
//! someone opened it.
//!
//! Every dynamic value goes through [`escape`]. Inventory strings come from
//! `/proc` and `/sys` on a machine DARCBench does not control, so they are
//! untrusted input as far as this renderer is concerned.

use std::borrow::Cow;

use darcbench_protocol::ResultState;

use crate::bundle::Bundle;
use crate::measurement::bytes as size;
use crate::score_notes;

mod raw;

/// Characters that must not reach the document as themselves.
fn needs_escaping(ch: char) -> bool {
    matches!(ch, '&' | '<' | '>' | '"' | '\'')
}

/// Escapes text for insertion into HTML element content or a quoted attribute.
///
/// Borrows when there is nothing to escape, which is the case for almost every
/// value in a report - metric keys, units, digests, versions. Only genuinely
/// hostile or unusual inventory strings pay for a copy.
pub fn escape(input: &str) -> Cow<'_, str> {
    let Some(first) = input.find(needs_escaping) else {
        return Cow::Borrowed(input);
    };
    let mut out = String::with_capacity(input.len() + 16);
    out.push_str(&input[..first]);
    for ch in input[first..].chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    Cow::Owned(out)
}

/// Allow narrow diagnostic columns to wrap at path and word boundaries.
/// Keep the characters of the key intact for selection and copying.
fn diagnostic_key(key: &str) -> String {
    escape(key)
        .replace('/', "/<wbr>")
        .replace('.', ".<wbr>")
        .replace('_', "_<wbr>")
}

fn fmt_score(value: Option<f64>) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{v:.0}"),
        _ => "-".to_string(),
    }
}

fn state_class(state: ResultState) -> &'static str {
    match state {
        ResultState::Invalid => "bad",
        ResultState::Partial | ResultState::Custom | ResultState::Local => "warn",
        _ => "ok",
    }
}

/// Renders a complete, printable HTML report.
pub fn render(bundle: &Bundle) -> String {
    // A report can be regenerated from a file long after the run. A recorded
    // verdict or the presence of a signature alone does not verify that file.
    render_checked(bundle, crate::verify_offline(bundle))
}

/// Generate the same report for a bundle already authenticated in memory.
pub fn render_authenticated(bundle: &crate::AuthenticatedBundle) -> String {
    render_checked(bundle, bundle.verify_offline())
}

fn render_checked(bundle: &Bundle, checked: crate::ValidationOutcome) -> String {
    let mut html = String::with_capacity(16 * 1024);
    html.push_str(HEAD);

    // --- header -----------------------------------------------------------
    html.push_str(&format!(
        r#"<header class="hdr">
  <h1 class="brand"><span class="mark">DARC//BENCH</span>
    <span class="sub">Deployment &middot; Application &middot; Runtime &middot; Compute</span></h1>
  <div class="runmeta">
    <div><span class="k">Run</span> <code>{run}</code></div>
    <div><span class="k">Profile</span> {profile}</div>
    <div><span class="k">Workload</span> {workload}</div>
    <div><span class="k">Elapsed</span> {seconds}.{millis:03} s</div>
    <div><span class="k">Finished</span> {finished}</div>
  </div>
</header>
<p class="reading">Scroll wide tables sideways. Expand the details you want to print.</p>"#,
        run = escape(bundle.run.run_id.as_str()),
        profile = escape(bundle.run.profile.as_str()),
        workload = bundle
            .run
            .workload_profile
            .map_or("unrecorded", darcbench_protocol::Profile::as_str),
        seconds = bundle.run.duration_ms / 1000,
        millis = bundle.run.duration_ms % 1000,
        finished = escape(&bundle.run.finished_at.to_rfc3339()),
    ));

    let show_scores = bundle.source_allows_scores()
        && checked.verdict.state != ResultState::Invalid
        && checked.signature_valid == Some(true)
        && checked.recomputation_matched == Some(true);
    if !show_scores {
        html.push_str(
            r#"<div class="banner warn-banner"><strong>Invalid result. Scores withheld.</strong>
            Retain the measurements for diagnosis only. Check both verdicts and the local verification findings.</div>"#,
        );
    }
    if show_scores && bundle.scores.uncalibrated {
        html.push_str(&format!(
            r#"<div class="banner">
  <strong>Provisional scores.</strong> The DARCBench scoring model
  (<code>{model}</code>) has not yet been calibrated against a physical
  <code>{reference}</code> reference machine. These scores use provisional targets.
  Use them for diagnosis only. They cannot be ranked or compared with a calibrated release.
</div>"#,
            model = escape(&bundle.scores.scoring_model),
            reference = escape(&bundle.scores.reference_profile),
        ));
    }

    if let Some(target) = bundle.run.conditions().target_summary() {
        html.push_str(&format!(
            r#"<div class="banner"><strong>Endurance timing.</strong> {target}.
            The target guides whether to start another whole cycle. Elapsed time includes setup
            and shutdown. The difference alone does not explain why the run ended.</div>"#
        ));
    }

    if let Some(reason) = &bundle.run.stopped_because {
        html.push_str(&format!(
            r#"<div class="banner warn-banner"><strong>This run was stopped early.</strong>
            {}</div>"#,
            escape(reason),
        ));
    }

    if !bundle.run.guards_not_enforced.is_empty() {
        // A guard that never fired and a guard that was never armed look
        // identical in a bundle otherwise, and a reader weighing whether to
        // trust a number needs to know which one they are looking at.
        html.push_str(
            r#"<div class="banner warn-banner"><strong>Not every guard could run here.</strong>
            <ul>"#,
        );
        for guard in &bundle.run.guards_not_enforced {
            html.push_str(&format!("<li>{}</li>", escape(guard)));
        }
        html.push_str("</ul></div>");
    }

    let diagnostics = (checked.evidence.is_ok()
        && (!bundle.modules.is_empty() || !bundle.run.modules.is_empty()))
    .then(|| crate::performance_diagnostics(bundle));
    let sustained = bundle.scores.sustained.as_ref().filter(|_| {
        show_scores
            && diagnostics
                .as_ref()
                .is_some_and(|d| d.aggregate_retention.is_some())
    });
    if show_scores {
        render_score_cards(&mut html, bundle, checked.verdict.state, sustained);
    }

    if let Some(report) = diagnostics
        .as_ref()
        .filter(|d| !d.incomplete_modules.is_empty())
    {
        html.push_str(&format!(
            r#"<p class="banner warn-banner"><strong>Incomplete workload settings.</strong>
            Affected modules &middot; {}. The run lacks enough evidence to compare these modules
            across cycles. The original figures remain available in <code>bundle.json</code>.</p>"#,
            escape(&report.incomplete_modules.join(", ")),
        ));
    }
    if let Some(report) = diagnostics
        .as_ref()
        .filter(|d| !d.changed_modules.is_empty())
    {
        html.push_str(&format!(
            r#"<p class="banner warn-banner"><strong>Workload settings changed between cycles.</strong>
            Affected modules &middot; {}. The signed figures combine different configurations.
            They cannot establish how much performance the server retained.</p>"#,
            escape(&report.changed_modules.join(", ")),
        ));
    }
    // --- sustained performance ----------------------------------------------
    //
    // Placed above the verdict rather than beside the telemetry, because on a
    // cycling run this *is* the headline. A machine that scores 900 and keeps
    // 40% of it is a worse buy than one that scores 700 and keeps all of it,
    // and a reader who has to scroll past the environment table to learn that
    // has been told in the wrong order.
    if let (Some(sustained), Some(diagnosis)) = (sustained, &bundle.sustained_diagnosis) {
        let banner = if sustained.declined() {
            "banner warn-banner"
        } else {
            "banner"
        };
        html.push_str(&format!(
            r#"<section><h2>Sustained performance</h2>
            <details class="{banner}"><summary>Interpretation recorded by the original agent</summary>
            <p>These observations alone cannot establish a cause. An aggregate can also hide
            losses in individual metrics.</p><strong>{cause}</strong> {explanation}</details>
            <table><tbody>
            <tr><th>Window retention</th><td>{retention:.1}% of the opening window</td></tr>
            <tr><th>Cycles in retention</th><td>{cycles}</td></tr>
            <tr><th>Scored from</th><td>cycle {scored} (the last complete one)</td></tr>
            <tr><th>Steal time</th><td>{steal}</td></tr>
            <tr><th>Clock change</th><td>{freq}</td></tr>
            <tr><th>Temperature change</th><td>{temp}</td></tr>
            </tbody></table>"#,
            cause = escape(diagnosis.cause.label()),
            explanation = escape(&diagnosis.explanation),
            retention = sustained.retention * 100.0,
            cycles = sustained.cycles,
            scored = sustained.scored_cycle,
            steal = if diagnosis.evidence.samples == 0 || diagnosis.evidence.steal_windows_available == Some(false) {
                "Insufficient telemetry".to_string()
            } else {
                format!("{:.1}% at the start, {:.1}% at the end, standard deviation {:.1} points",
                    diagnosis.evidence.steal_pct_opening,
                    diagnosis.evidence.steal_pct_closing,
                    diagnosis.evidence.steal_pct_stddev)
            },
            freq = diagnosis
                .evidence
                .frequency_drop
                .map(|d| format!("{:+.1}%", -d * 100.0))
                .unwrap_or_else(|| "Insufficient frequency observations".into()),
            temp = diagnosis
                .evidence
                .temperature_rise_c
                .map(|t| format!("{t:+.0} C"))
                .unwrap_or_else(|| "Insufficient temperature observations".into()),
        ));

        if let Some((key, value)) = sustained.worst_metric() {
            html.push_str(&format!(
                "<p>Lowest recorded retention &middot; <code>{}</code> {:.0}%</p>",
                escape(key),
                value * 100.0
            ));
        }
        html.push_str("</section>");
    }

    if let Some(report) = diagnostics {
        if let Some(v) = report
            .variation
            .as_ref()
            .filter(|_| checked.score_card == Some(Ok(())))
        {
            render_variation(&mut html, v);
        }
        render_diagnostics(&mut html, &report);
    }

    if show_scores && bundle.scores.weak_link_applied {
        html.push_str(&format!(
            r#"<div class="banner warn-banner"><strong>Weak-link cap applied.</strong>
            The aggregate after stability was {uncapped}. The model limited it to {capped},
            four times the weakest category (balance index {balance}).
            See <code>docs/SCORING-SYSTEM.md</code>.</div>"#,
            uncapped = fmt_score(bundle.scores.uncapped_total),
            capped = fmt_score(bundle.scores.total),
            balance = bundle
                .scores
                .balance_index
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "n/a".into()),
        ));
    }

    // --- verdict -----------------------------------------------------------
    html.push_str(&format!(
        r#"<section><h2>Local verification</h2><p class="state {cls}">{state:?}</p><ul class="reasons">"#,
        cls = state_class(checked.verdict.state),
        state = checked.verdict.state,
    ));
    if checked.verdict.reasons.is_empty() {
        html.push_str("<li>No findings.</li>");
    }
    for reason in &checked.verdict.reasons {
        html.push_str(&format!("<li>{}</li>", escape(&format!("{reason:?}"))));
    }
    if let Some(field) = &checked.mismatch_field {
        html.push_str(&format!(
            "<li>Mismatch in <code>{}</code></li>",
            escape(field)
        ));
    }
    if let Ok(counts) = checked.evidence {
        html.push_str(&format!(
            "<li>{} metric summaries checked against samples. {} summaries without retained samples.</li>
            <li>Module coverage across all passes &middot; {} contracts checked, {} unknown,
            {} incomplete attempts, {} skipped or unstarted. An unknown contract permits
            general consistency checks only.</li>
            <li>{} completed or degraded results lack verified comparison facts.
            {} modules changed settings across cycles.</li>",
            counts.sampled_metrics, counts.summary_only_metrics,
            counts.contract_checked_modules, counts.unknown_contract_modules,
            counts.incomplete_modules, counts.unattempted_modules,
            counts.missing_comparability_records, counts.changed_comparability_modules,
        ));
        if counts.empty_web_capacity_windows != 0 {
            html.push_str(&format!(
                "<li>Web capacity windows with no requests dispatched &middot; {}.
                The median uses positive rates only. It cannot establish steady capacity
                for the affected series.</li>",
                counts.empty_web_capacity_windows,
            ));
        }
        if counts.cpu_allocation_gaps != 0 {
            html.push_str(
                "<li>CPU quota, affinity or worker count could not be established.
                Comparisons involving this run are uncertain.</li>",
            );
        }
        if counts.system_inventory_gaps != 0 {
            html.push_str(&format!(
                "<li>Other inventory fields unavailable for comparison &middot; {}. See Environment.</li>",
                counts.system_inventory_gaps,
            ));
        }
        if counts.unresolved_web_latencies != 0 {
            html.push_str(&format!(
                "<li>Web latency series with a zero timing despite successful responses &middot; {}.
                The clock did not resolve these observations. The affected series cannot support a comparison.</li>",
                counts.unresolved_web_latencies,
            ));
        }
        if counts.unresolved_network_paths != 0 {
            html.push_str(&format!(
                "<li>Network metrics with changing endpoints or IP families &middot; {}.
                Their original values remain visible. A retention comparison needs a stable set of contributors.</li>",
                counts.unresolved_network_paths,
            ));
        }
        if counts.unresolved_cache_latencies != 0 {
            html.push_str(&format!(
                "<li>Valkey PING metrics reported as zero &middot; {}.
                The client measures whole milliseconds and rounds the mean. Values of zero
                stay in the raw data and cannot enter the score or support a comparison.</li>",
                counts.unresolved_cache_latencies,
            ));
        }
        if counts.unresolved_storage_targets != 0 {
            html.push_str(&format!(
                "<li>Storage results without a verified scratch device &middot; {}.
                The visible disk list alone cannot identify which volume held the file.
                Direct comparison and cross-cycle storage retention are unavailable.</li>",
                counts.unresolved_storage_targets,
            ));
        }
        if counts.undersampled_storage_tails != 0 {
            html.push_str(&format!(
                "<li>QD1 p99 series below 100 operations per repetition &middot; {}.
                The affected series cannot support a comparison. Aggregate retention
                is unavailable even if the opening and closing cycles had enough operations.</li>",
                counts.undersampled_storage_tails,
            ));
        }
        if counts.unresolved_storage_tails != 0 {
            html.push_str(&format!(
                "<li>QD1 p99 series with a measured rank below timer resolution &middot; {}.
                These observations remain in the raw data and cannot support a comparison.</li>",
                counts.unresolved_storage_tails,
            ));
        }
    }
    html.push_str(&format!(
        "</ul><p class=\"note\">Checked with {}. The bundle records {:?} under {}.</p></section>",
        escape(&checked.verdict.validator_version),
        bundle.verdict.state,
        escape(&bundle.verdict.validator_version)
    ));

    // --- environment --------------------------------------------------------
    let env = &bundle.environment;
    let [visible_ram, cgroup_cap, ram_headroom] = env.memory_capacity().labels();
    html.push_str("<section><h2>Environment</h2><table><tbody>");
    let rows: Vec<(&str, String)> = vec![
        ("Scope", format!("{:?}", env.platform.scope)),
        (
            "Virtualization",
            env.platform
                .virtualization
                .clone()
                .unwrap_or_else(|| "none detected".into()),
        ),
        (
            "CPU",
            env.cpu.model.clone().unwrap_or_else(|| "unknown".into()),
        ),
        ("Worker limit", env.cpu.logical_cpus.to_string()),
        (
            "Allowed logical CPUs",
            env.cpu
                .affinity_cpu_count
                .map_or_else(|| "unknown".into(), |n| n.to_string()),
        ),
        (
            "System CPU counters",
            env.cpu
                .proc_stat_cpu_count
                .map_or_else(|| "unknown".into(), |n| n.to_string()),
        ),
        (
            "Topology",
            format!(
                "{} physical core(s) / {} socket(s)",
                env.cpu
                    .physical_cores
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "?".into()),
                env.cpu
                    .sockets
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "?".into()),
            ),
        ),
        (
            "Governor",
            env.cpu.governor.clone().unwrap_or_else(|| "unknown".into()),
        ),
        visible_ram,
        cgroup_cap,
        ram_headroom,
        (
            "Kernel",
            env.platform
                .kernel_release
                .clone()
                .unwrap_or_else(|| "unknown".into()),
        ),
        (
            "Distribution",
            format!(
                "{} {}",
                env.platform.distribution.clone().unwrap_or_default(),
                env.platform
                    .distribution_version
                    .clone()
                    .unwrap_or_default()
            ),
        ),
        ("cgroup CPU limit", env.cpu_quota_description()),
        (
            "Agent",
            format!(
                "{} ({})",
                bundle.meta.agent_version, bundle.meta.build_profile
            ),
        ),
        ("Build target", bundle.meta.build_target.clone()),
    ];
    for (key, value) in rows {
        html.push_str(&format!(
            "<tr><th>{}</th><td>{}</td></tr>",
            escape(key),
            escape(value.trim())
        ));
    }
    html.push_str("</tbody></table><p class=\"note\">Visible RAM and system telemetry can span a larger scope than the benchmark. RAM headroom uses MemAvailable and the remaining capacity of each visible cgroup at inventory time, before benchmark reserves.</p>");
    if !env.gaps.is_empty() {
        html.push_str("<p class=\"note\">Undetermined: ");
        html.push_str(
            &env.gaps
                .iter()
                .map(|g| escape(&g.field))
                .collect::<Vec<_>>()
                .join(", "),
        );
        html.push_str("</p>");
    }
    html.push_str("</section>");

    // --- raw metrics ---------------------------------------------------------
    raw::render(&mut html, bundle);

    // --- telemetry ------------------------------------------------------------
    let t = &bundle.telemetry;
    let available = |count: Option<usize>, value: String| {
        if t.samples == 0 || count == Some(0) {
            return "unavailable".to_string();
        }
        match count {
            Some(n) if n < t.samples => format!("{value} ({n}/{} ticks)", t.samples),
            _ => value,
        }
    };
    let procfs = |count: Option<usize>, value: String| {
        if t.samples > 0 && count.is_none() {
            return format!("{value} (coverage unknown)");
        }
        available(count, value)
    };
    let cgroup = t.cgroup_cpu.as_ref().filter(|group| group.elapsed_usec > 0).map(|group| {
        let periods = match (group.throttled_periods, group.periods) {
            (Some(n), Some(total)) => format!("{n} of {total} periods"),
            _ => "unavailable".to_string(),
        };
        let duration = group.throttled_usec.map(|n| format!("{:.3} s", n as f64 / 1e6))
            .unwrap_or_else(|| "unavailable".into());
        format!("<tr><th>Mean cgroup CPU use</th><td>{:.2} CPU equivalents over {:.2} s ({} intervals). Includes all members of the subtree.</td></tr>\
                 <tr><th>Cgroup throttling</th><td>{periods}. Aggregate kernel time {duration}.</td></tr>",
                 group.usage_usec as f64 / group.elapsed_usec as f64, group.elapsed_usec as f64 / 1e6, group.intervals)
    }).unwrap_or_default();
    html.push_str(&format!(
        r#"<section><h2>Telemetry during the run</h2><table><tbody>
        <tr><th>Samples</th><td>{samples}</td></tr>
        <tr><th>Mean CPU busy</th><td>{busy}</td></tr>
        <tr><th>Peak residual CPU</th><td>{external}</td></tr>
        <tr><th>Mean / peak CPU steal</th><td>{steal}</td></tr>
        <tr><th>Mean I/O wait</th><td>{iowait}</td></tr>
        {cgroup}
        <tr><th>Peak load1</th><td>{load}</td></tr>
        <tr><th>Agent resident memory</th><td>{rss}</td></tr>
        <tr><th>Peak visible memory used</th><td>{memory}</td></tr>
        <tr><th>Peak visible swap used</th><td>{swap}</td></tr>
        <tr><th>Reported CPU frequency drift</th><td>{drift}</td></tr>
        {core_source}<tr><th>Peak CPU temperature</th><td>{temp}</td></tr>
        <tr><th>Minimum CPU thermal margin</th><td>{margin}</td></tr>
        </tbody></table></section>"#,
        samples = t.samples,
        core_source = t.cpu_core_coverage.map(|coverage| format!(
            "<tr><th>Temperature source</th><td>{} core channels. No package reading.{}{}{}</td></tr>",
            coverage.channels,
            if coverage.alarm { " Critical alarm reported." } else { "" },
            if coverage.at_max { " Core cooling limit reached." } else { "" },
            if t.cpu_critical_margin_partial { " Incomplete sensor coverage." } else { "" }
        )).unwrap_or_default(),
        margin = match (t.cpu_critical_margin_c_min, t.cpu_critical_margin_samples) {
            (Some(margin), Some(count)) if count > 0 => format!(
                "{margin:.1} &deg;C to the paired critical limit. {count}/{} samples.{}",
                t.samples,
                if t.cpu_critical_margin_partial {
                    " Partial sensor coverage."
                } else {
                    ""
                }
            ),
            _ => "unavailable".into(),
        },
        busy = available(t.cpu_samples, format!("{:.1}%", t.cpu_busy_pct_mean)),
        external = available(
            t.cpu_external_samples,
            format!(
                "{:.1}% of visible CPU capacity after process accounting. May include benchmark containers, child processes, kernel work or unrelated activity.",
                t.cpu_external_busy_pct_max
            )
        ),
        steal = available(
            t.cpu_samples,
            format!("{:.2}% / {:.2}%", t.cpu_steal_pct_mean, t.cpu_steal_pct_max)
        ),
        iowait = available(t.cpu_samples, format!("{:.2}%", t.cpu_iowait_pct_mean)),
        load = procfs(t.procfs_samples.map(|c| c.load1), format!("{:.2}", t.load1_max)),
        rss = t.agent_rss.map(|r| {
            let at = |value: Option<u64>| value.map(size).unwrap_or_else(|| "unavailable".to_owned());
            format!("First tick {}, last tick {}. Observed range {} to {} ({}/{} ticks). Process RSS includes shared pages. Sampling can miss brief peaks.",
                at(r.first_bytes),at(r.last_bytes),size(r.min_bytes),size(r.max_bytes),r.samples,t.samples)
        }).unwrap_or_else(|| "unavailable".to_owned()),
        memory = procfs(t.procfs_samples.map(|c| c.memory), size(t.mem_used_bytes_max)),
        swap = procfs(t.procfs_samples.map(|c| c.swap), size(t.swap_used_bytes_max)),
        drift = t
            .frequency_drop()
            .map(|d| format!("{:+.1}% from first to last observation", -d * 100.0))
            .unwrap_or_else(|| "not observable".into()),
        temp = t
            .cpu_temp_c_max
            .map(|v| format!("{v:.1} &deg;C"))
            .unwrap_or_else(|| "n/a".into()),
    ));

    // --- provenance ------------------------------------------------------------
    html.push_str(&format!(
        r#"<section><h2>Provenance</h2><table><tbody>
        <tr><th>Bundle schema</th><td>{schema}</td></tr>
        <tr><th>Event protocol</th><td>{proto}</td></tr>
        <tr><th>Scoring model</th><td>{model} (reference {reference})</td></tr>
        <tr><th>Signed agent digest</th><td><code>{agent}</code></td></tr>
        <tr><th>Environment digest</th><td><code>{envd}</code></td></tr>
        <tr><th>Event stream digest</th><td><code>{evd}</code> over {ev} event(s)</td></tr>
        <tr><th>Signature</th><td>{sig}</td></tr>
        </tbody></table></section>"#,
        schema = escape(&bundle.meta.schema),
        proto = escape(&bundle.meta.protocol),
        model = escape(&bundle.scores.scoring_model),
        reference = escape(&bundle.scores.reference_profile),
        agent = escape(
            bundle
                .meta
                .reported_executable_hash()
                .filter(|_| checked.signature_valid == Some(true))
                .unwrap_or("unavailable")
        ),
        envd = escape(&bundle.run.environment_digest),
        evd = escape(&bundle.run.events_digest),
        ev = bundle.run.event_count,
        sig = match &bundle.signature {
            Some(s) => format!(
                "{} &middot; {} &middot; key <code>{}</code>",
                escape(&s.algorithm),
                if checked.signature_valid == Some(true) {
                    "valid"
                } else {
                    "invalid"
                },
                escape(&s.key_id)
            ),
            None => "unsigned".to_string(),
        },
    ));

    html.push_str(FOOT);
    html
}

fn render_score_cards(
    html: &mut String,
    bundle: &Bundle,
    state: ResultState,
    sustained: Option<&darcbench_scoring::SustainedOutcome>,
) {
    // --- score summary -----------------------------------------------------
    html.push_str(&format!(
        r#"<section class="scores">
  <div class="total {tclass}">
    <div class="label">DARCBench Total Score</div>
    <div class="value">{total}</div>
    <div class="note">{tnote}</div>
  </div>
  <div class="grid">"#,
        tclass = state_class(state),
        total = fmt_score(bundle.scores.total),
        tnote = score_notes::coverage(&bundle.scores),
    ));

    for category in &bundle.scores.categories {
        // The basket, not just the count. Two runs can compute the same-named
        // category from different workloads - Web with and without PHP is the
        // live case - and a reader comparing two reports needs to see which
        // ones, or the comparison is between two different questions.
        let basket = if category.modules.is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"note\">from {}</div>",
                escape(&category.modules.join(", "))
            )
        };
        html.push_str(&format!(
            r#"<div class="card"><div class="label">{label}</div><div class="value">{score}</div>
               <div class="note">{n} metric(s) &middot; {weights}</div>{basket}</div>"#,
            label = escape(&category.label),
            score = fmt_score(Some(category.score)),
            n = category.metric_count,
            weights = score_notes::weight(&bundle.scores, category),
        ));
    }
    for (key, value) in &bundle.scores.facets {
        html.push_str(&format!(
            r#"<div class="card"><div class="label">{label}</div><div class="value">{score}</div>
               <div class="note">derived facet</div></div>"#,
            label = escape(&key.replace('_', " ")),
            score = fmt_score(Some(*value)),
        ));
    }
    html.push_str(&format!(
        r#"<div class="card"><div class="label">Stability Score</div><div class="value">{stab}</div>
           <div class="note">{note}</div></div>"#,
        stab = fmt_score(
            bundle
                .scores
                .median_cv
                .map(|_| bundle.scores.stability_score)
        ),
        note = score_notes::stability(&bundle.scores),
    ));
    if let Some(sustained) = sustained {
        html.push_str(&format!(
            r#"<div class="card"><div class="label">Sustained Performance Score</div>
               <div class="value">{score}</div>
               <div class="note">Window retention {kept:.0}% across {cycles} complete cycles</div></div>"#,
            score = fmt_score(Some(sustained.score)),
            kept = sustained.retention * 100.0,
            cycles = sustained.cycles,
        ));
    }
    html.push_str("</div>");
    if let Some(note) = score_notes::withheld(&bundle.scores) {
        html.push_str(&format!(r#"<p class="note">{}</p>"#, escape(&note)));
    }
    if bundle.scores.total.is_some() {
        html.push_str(
            "<p class=\"note\">Mean weights describe the geometric mean before stability and
             the weak-link cap. Facets carry no extra weight. Category coverage does not
             establish that every planned module completed.</p>",
        );
        if !bundle.scores.weak_link_applied {
            html.push_str("<p class=\"note\">No weak-link reduction recorded.</p>");
        }
    }
    html.push_str("</section>");
}

fn render_web_capacity(html: &mut String, report: &crate::PerformanceDiagnostics) {
    let mut cycles = report
        .cycles
        .iter()
        .filter_map(|row| Some((row.cycle, row.web_capacity.as_ref()?)))
        .peekable();
    if cycles.peek().is_none() {
        return;
    }
    html.push_str(
        "<h3>Web capacity on loopback</h3>
        <p>CPU covers the client, origin and other agent threads. One fully used core
        equals 100%. The volume counts successful response bodies across measured
        windows. These transfers stay on this machine and can mostly measure local copying.
        CPU per response measures work across threads. Use the latency table for waiting time.</p>
        <p>CPU coverage counts timed windows. Missing clocks hide the aggregate CPU percentage.
        Errors, idle windows or zero CPU deltas also hide CPU per response.</p>",
    );
    for (cycle, web) in cycles {
        html.push_str(&format!(
            "<details open><summary>Cycle {cycle} &middot; {} connections</summary>
            <div class=\"scroll\" role=\"group\" tabindex=\"0\" aria-label=\"Loopback capacity, cycle {cycle}\"><table><thead><tr><th>Workload</th><th>Responses</th><th>Errors</th>
            <th>Idle windows</th><th>Body MiB</th><th>CPU coverage</th><th>CPU %</th>
            <th>CPU µs/response</th></tr></thead><tbody>",
            web.connections,
        ));
        for s in &web.shapes {
            let number = |v: Option<f64>| v.map_or_else(|| "—".to_string(), |n| format!("{n:.2}"));
            html.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:.2}</td>
                 <td>{}/{}</td><td>{}</td><td>{}</td></tr>",
                s.key,
                s.completed,
                s.errors,
                s.empty_windows,
                s.body_bytes as f64 / 1048576.0,
                s.cpu_windows,
                s.repetitions,
                number(s.process_cpu_pct),
                number(s.cpu_us_per_success),
            ));
        }
        html.push_str("</tbody></table></div></details>");
    }
}

fn render_pgbench(html: &mut String, report: &crate::PerformanceDiagnostics) {
    use crate::measurement::{milliseconds, time_share};
    let mut phases = report
        .cycles
        .iter()
        .flat_map(|cycle| cycle.pgbench_timing.iter().map(move |t| (cycle.cycle, t)))
        .peekable();
    let Some((_, first)) = phases.peek() else {
        return;
    };
    html.push_str(&format!(
        "<h3>PostgreSQL dispatch delay</h3>
         <p>At {} transactions per second, {} clients can spend at most {} ms on
         average per transaction after dispatch to sustain the target. Even a
         lower mean can hide delays when requests arrive in bursts.</p>",
        first.offered_tps,
        first.clients,
        first.client_budget_ms()
    ));
    html.push_str(
        "<p>Scheduled latency includes time waiting to start a transaction. Lag share
         divides total dispatch lag by total scheduled latency across the same transactions.
         After dispatch includes client and database work. A saturated generator can also
         reflect clients waiting for earlier transactions to finish.</p>
         <p>Each time column shows mean and observed p95 in milliseconds.
         Subtract lag inside each transaction before ranking. Percentiles do not add.
         A dash means fewer than 20 transactions. Saturation uses the rounded mean
         lag reported by pgbench. All recorded metrics and scores stay unchanged.</p>
         <div class=\"scroll\" role=\"group\" tabindex=\"0\" aria-label=\"PostgreSQL dispatch delay\"><table><thead><tr><th>Cycle</th><th>Phase</th><th>Offered tx/s</th>
         <th>Transactions</th><th>Scheduled<br>mean / p95</th><th>Lag<br>mean / p95</th>
         <th>After dispatch<br>mean / p95</th><th>Lag share</th><th>Generator</th></tr></thead><tbody>",
    );
    for (cycle, t) in phases {
        let pair = |mean, us: Option<u64>| {
            let p95 = us.map_or_else(|| "—".into(), |n| format!("{:.3}", n as f64 / 1000.));
            format!("{} / {p95}", escape(&milliseconds(mean)))
        };
        let tail = t.p95.as_ref();
        let state = if t.generator_saturated {
            "Saturated"
        } else {
            "Within tolerance"
        };
        html.push_str(&format!(
            "<tr><td>{cycle}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{state} ({:.3} ms, limit {} ms)</td></tr>",
            escape(t.phase), t.offered_tps, t.transactions,
            pair(t.mean_scheduled_ms(), tail.map(|p| p.scheduled_us)),
            pair(t.mean_lag_ms(), tail.map(|p| p.lag_us)),
            pair(t.mean_after_dispatch_ms(), tail.map(|p| p.after_dispatch_us)),
            escape(&time_share(t.lag_share())), t.reported_lag_ms, t.tolerance_ms,
        ));
    }
    html.push_str("</tbody></table></div>");
}

fn render_web_latency(html: &mut String, report: &crate::PerformanceDiagnostics) {
    let mut cycles = report
        .cycles
        .iter()
        .filter_map(|row| Some((row.cycle, row.web_latency.as_ref()?)))
        .peekable();
    if cycles.peek().is_none() {
        return;
    }
    html.push_str(
        "<h3>Web latency under load</h3>
        <p>The client and origin share this machine. Matching percentages of capacity
        can produce different request rates. Compare the offered load before interpreting
        a latency change. Dispatch delay covers all requests. Response p99 includes
        dispatch delay and covers successful requests only. Latency retention
        excludes windows with errors or a saturated schedule. For p99 it
        also excludes windows with fewer than 100 successful responses.</p>
        <p>Ranks start at one. Ties can leave fewer strictly slower responses than
        positions above the rank. A dash means no success or no clock reading.</p>",
    );
    for (cycle, web) in cycles {
        let thin = web
            .repetitions
            .iter()
            .filter(|w| (100..200).contains(&w.completed))
            .count();
        let maxima = web
            .repetitions
            .iter()
            .filter(|w| (1..100).contains(&w.completed))
            .count();
        html.push_str(&format!(
            "<details open><summary>Cycle {cycle} &middot; offered {:.2} requests/s &middot; {:.2}% of small-object capacity</summary>",
            web.offered_rate_per_s, 100.0 * web.load_share,
        ));
        if thin > 0 {
            html.push_str(&format!(
                "<p>Only one position lies above the p99 rank in {thin} of {} repetitions.</p>",
                web.repetitions.len(),
            ));
        }
        if maxima > 0 {
            html.push_str(&format!(
                "<p>The p99 equals the maximum by construction in {maxima} of {} repetitions.</p>",
                web.repetitions.len(),
            ));
        }
        html.push_str(
            r#"<div class="scroll" role="group" tabindex="0" aria-label="Web response times"><table class="metrics"><thead><tr>
            <th>Rep</th><th>Successes</th><th>Errors</th><th>Achieved/s</th>
            <th>Delay p99 (ms)</th><th>Response p99 (ms)</th><th>Rank</th>
            <th>Above</th><th>Slower</th><th>Process CPU</th><th>Saturated</th>
            </tr></thead><tbody>"#,
        );
        for window in &web.repetitions {
            html.push_str(&format!(
                "<tr><th>{}</th><td>{}</td><td>{}</td><td>{:.2}</td><td>{:.6}</td>",
                window.rep,
                window.completed,
                window.errors,
                window.achieved_rate_per_s,
                window.slip_p99_ms,
            ));
            if let Some(tail) = &window.p99 {
                let value = if tail.value_ms == 0.0 {
                    "unresolved".to_owned()
                } else {
                    format!("{:.6}", tail.value_ms)
                };
                html.push_str(&format!(
                    "<td>{value}</td><td>{}</td><td>{}</td><td>{}</td>",
                    tail.rank, tail.positions_above_rank, tail.strictly_slower,
                ));
            } else {
                html.push_str("<td>—</td><td>—</td><td>—</td><td>—</td>");
            }
            html.push_str(&format!(
                "<td>{}</td><td>{}</td></tr>",
                window
                    .process_cpu_pct
                    .map_or_else(|| "—".to_string(), |value| format!("{value:.1}%")),
                if window.saturated { "Yes" } else { "No" },
            ));
        }
        html.push_str("</tbody></table></div></details>");
    }
}

fn render_cpu_scaling(html: &mut String, report: &crate::PerformanceDiagnostics) {
    let Some(cpu) = &report.cpu_scaling else {
        return;
    };
    html.push_str("<h3>CPU parallel scaling</h3>");
    if cpu.degraded_cycles > 0 {
        html.push_str(&format!(
            "<p class=\"note\">Includes {} degraded CPU cycle(s) out of {}. Review their warnings before interpreting these ratios.</p>",
            cpu.degraded_cycles, cpu.cycles
        ));
    }
    if let Some(t) = cpu.affinity_topology {
        let shape = if t.includes_siblings {
            "Some allowed logical CPUs share a core."
        } else {
            "The set allows one logical CPU per core."
        };
        html.push_str(&format!(
            "<p>CPU affinity allowed {} logical CPUs on {} reported cores. {shape} Actual worker placement is unknown.</p>",
            t.allowed_cpus, t.reported_cores
        ));
    }
    html.push_str(&format!(
        r#"<p>{} logical workers versus one. Each cycle pairs the median rate with multiple
        workers and the median with one. Speedup is the median of these ratios across
        {} matched cycle(s). Efficiency divides speedup by the worker count.
        It can exceed 100% and does not measure CPU utilization.</p>
        <p>The last column shows how far the median speedup could move if up to one
        timed observation in each series in every cycle changed. This sensitivity
        check has no confidence level. It leaves the score unchanged.</p>
        <div class="scroll" role="group" tabindex="0" aria-label="Worker speedup by kernel"><table class="metrics"><thead><tr>
        <th scope="col">Kernel</th><th scope="col">Speedup</th><th scope="col">Efficiency</th>
        <th scope="col">Observed range</th><th scope="col">One replacement per series</th>
        </tr></thead><tbody>"#,
        cpu.workers, cpu.cycles
    ));
    for k in &cpu.kernels {
        let [lo, hi] = k.speedup_after_one_replacement;
        // Keep all ratios, including the break-even point, distinguishable.
        let [center, min, max, low, high, _] =
            crate::measurement::format_row([k.speedup, k.min_speedup, k.max_speedup, lo, hi, 1.]);
        let range = |a: String, b: String| {
            if a == b {
                a
            } else {
                format!("{a}–{b}")
            }
        };
        html.push_str(&format!(
            r#"<tr><th scope="row">{}</th><td>{center}×</td><td>{:.1}%</td><td>{}×</td><td>{}×</td></tr>"#,
            escape(k.key), 100. * k.efficiency, range(min, max), range(low, high)
        ));
    }
    html.push_str("</tbody></table></div>");
}

fn render_memory_plan(html: &mut String, report: &crate::PerformanceDiagnostics) {
    let mut plans = report
        .cycles
        .iter()
        .filter_map(|row| Some((row.cycle, row.memory_plan.as_ref()?)))
        .peekable();
    if plans.peek().is_none() {
        return;
    }
    html.push_str(
        r#"<h3>Memory working sets</h3>
        <p>Sizes apply to one stream. Copy uses two streams and triad uses three.
        The last-level cache (LLC) total assumes each worker can occupy a different
        eligible domain until all domains are used. A streaming size below twice
        the relevant cache capacity can bias the result. The cache probe should
        fit within a worker's L2 allowance. An equal size leaves no room for
        other data in that model. Placement, migration and actual DRAM
        traffic remain unknown. A cycle range groups consecutive identical plans.</p>
        <div class="scroll" role="group" tabindex="0" aria-label="Memory working sets"><table class="metrics"><thead><tr>
        <th>Cycle</th><th>Workers</th><th>Single</th><th>Per worker</th><th>Multi total</th>
        <th>LLCs</th><th>Largest LLC</th><th>Simultaneous LLC</th>
        <th>Largest L2</th><th>L2 per worker</th><th>Probe</th><th>Cache check</th>
        </tr></thead><tbody>"#,
    );
    while let Some((first, plan)) = plans.next() {
        let mut last = first;
        while let Some((cycle, _)) =
            plans.next_if(|(n, p)| last.checked_add(1) == Some(*n) && *p == plan)
        {
            last = cycle;
        }
        let range = raw::range(first, last);
        html.push_str(&format!(
            "<tr><th>{range}</th><td>{}</td><td>{}</td><td>{}</td><td>{}</td>",
            plan.threads,
            size(plan.single_bytes),
            size(plan.multi_bytes_per_thread),
            size(plan.multi_bytes_aggregate)
        ));
        let mut issues = Vec::new();
        if let Some(r) = &plan.cache_review {
            html.push_str(&format!(
                "<td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>",
                r.last_level_domains,
                size(r.largest_llc_bytes),
                size(r.concurrent_llc_bytes),
                size(r.largest_l2_bytes),
                size(r.shared_l2_bytes_per_worker)
            ));
            if r.single_small {
                issues.push("Small single buffer");
            }
            if r.multi_small {
                issues.push("Small multi working set");
            }
            if r.cache_may_spill {
                issues.push("Probe exceeds L2 share");
            } else if plan.cache_bytes == r.shared_l2_bytes_per_worker {
                issues.push("Probe equals modeled L2 share");
            }
            if issues.is_empty() {
                issues.push("Within size thresholds");
            }
        } else {
            html.push_str(r#"<td colspan="5">—</td>"#);
            issues.push(if plan.domain_check_supported {
                "Incomplete cache coverage"
            } else {
                "No domain check in this version"
            });
        }
        html.push_str(&format!(
            "<td>{}</td><td>{}</td></tr>",
            size(plan.cache_bytes),
            issues.join(" · ")
        ));
    }
    html.push_str("</tbody></table></div>");
}

fn render_write_windows(html: &mut String, report: &crate::PerformanceDiagnostics) {
    if report
        .cycles
        .iter()
        .all(|row| row.storage_write_windows.is_empty())
    {
        return;
    }
    html.push_str(
        "<h3>Storage write windows</h3>
        <p>With five measured repetitions the workload compares the last value
        with the first. Only this check triggers the storage warning below 70%.
        The diagnostic compares the medians of the last two and first two.
        Both invert sync cost so lower retention always means worse performance.
        Differences show sensitivity to window size. Neither establishes steady state.</p>
        <div class=\"scroll\" role=\"group\" tabindex=\"0\" aria-label=\"Storage write windows\"><table><thead><tr><th>Cycle</th><th>Metric</th><th>Workload (1 per end)</th>
        <th>Diagnostic (2 per end)</th><th>Interpretation</th></tr></thead><tbody>",
    );
    for cycle in &report.cycles {
        for row in &cycle.storage_write_windows {
            let finding = match (row.opposite_directions, row.threshold_disagreement) {
                (true, true) => "Opposite trends and different sides of 70%",
                (true, false) => "Opposite trends",
                (false, true) => "Different sides of 70%",
                (false, false) => "No reversal or threshold change",
            };
            // Keep both thresholds distinct when two decimal places would
            // make a reversal or a warning appear to contradict the table.
            let [workload, diagnostic, _, _] = crate::measurement::format_row([
                row.workload_ratio * 100.0,
                row.diagnostic_ratio * 100.0,
                70.0,
                100.0,
            ]);
            html.push_str(&format!(
                "<tr><td>{}</td><td><code>{}</code></td><td>{workload}%</td><td>{diagnostic}%</td><td>{finding}</td></tr>",
                cycle.cycle, escape(&row.key)
            ));
        }
    }
    html.push_str("</tbody></table></div>");
}

fn render_storage_calibration(html: &mut String, report: &crate::PerformanceDiagnostics) {
    if report
        .cycles
        .iter()
        .all(|row| row.storage_calibration.is_empty())
    {
        return;
    }
    html.push_str(
        r#"<details><summary>Storage calibration</summary>
        <p>The final three probes each ran the same number of operations. Their
        median time sets the projection. Setup includes every probe and the ramp.
        A budget limit can shorten the search or cap the repetition.</p>
        <p>Random QD1 repetitions run at least 100 operations when the projection
        puts that amount of work within four target windows. Slower projections
        keep the shorter repetition and withhold p99.</p>
        <div class="scroll" role="group" tabindex="0" aria-label="Storage calibration"><table class="metrics"><thead><tr><th>Cycle</th>
        <th>Operation</th><th>Target (ms)</th><th>Probes</th>
        <th>Operations per final probe</th><th>Final three (ms)</th>
        <th>Setup (ms)</th><th>Projected</th><th>Used</th><th>Decision</th>
        <th>Budget limited</th></tr></thead><tbody>"#,
    );
    for cycle in &report.cycles {
        for row in &cycle.storage_calibration {
            let [a, b, c] = row.final_probe_elapsed_ns.map(|t| t as f64 / 1_000_000.0);
            let reason = match row.selection {
                "target" => "Target duration",
                "phase_limit" => "Phase limit",
                "tail_floor" => "100 for p99",
                "slow_tail" => "Too slow for p99",
                _ => "Unknown",
            };
            html.push_str(&format!(
                "<tr><th>{}</th><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{a:.6} / {b:.6} / {c:.6}</td><td>{:.6}</td><td>{}</td><td>{}</td><td>{reason}</td><td>{}</td></tr>",
                cycle.cycle, diagnostic_key(row.key), row.target_ms, row.probe_count, row.final_probe_operations,
                row.setup_ns as f64 / 1_000_000.0, row.projected_operations, row.operations_per_repetition,
                if row.budget_limited { "Yes" } else { "No" },
            ));
        }
    }
    html.push_str("</tbody></table></div></details>");
}

fn render_tail_depth(html: &mut String, report: &crate::PerformanceDiagnostics) {
    let mut sizes = std::collections::BTreeMap::new();
    let mut changed = false;
    for tail in report.cycles.iter().flat_map(|row| &row.storage_tails) {
        changed |= sizes
            .insert(tail.key, tail.operations_per_repetition)
            .is_some_and(|n| n != tail.operations_per_repetition);
    }
    if sizes.is_empty() {
        return;
    }
    html.push_str("<h3>Random 4 KiB latency</h3>");
    if changed {
        html.push_str("<p><strong>Sample sizes changed between cycles.</strong> The nearest rank can move relative to rare slow operations even when the latency distribution stays constant. Check the counts before attributing a change to the device.</p>");
    }
    html.push_str(
        r#"<details open><summary>Latency in milliseconds and p99 rank</summary>
        <p>Each value is the median of per-repetition nearest ranks. A dash
        means the version lacks this diagnostic, a rank fell below the clock
        resolution or the repetition had too few operations. The minimum sizes
        for p50, p95, p99 and p99.9 are 2, 20, 100 and 1,000.
        One position above a rank gives little information about the tail.
        Ranks start at one and higher positions can contain tied values.
        Synchronous jobs count software
        workers. The device queue depth is unknown.</p>
        <div class="scroll" role="group" tabindex="0" aria-label="Random 4 KiB latency"><table class="metrics"><thead><tr><th>Cycle</th>
        <th>Operation</th><th>p50</th><th>p95</th><th>p99</th><th>p99.9</th>
        <th>Jobs</th><th>Operations per repetition</th>
        <th>p99 rank</th><th>Positions above</th></tr></thead><tbody>"#,
    );
    let ms = |v: Option<f64>| v.map_or_else(|| "—".to_string(), |x| format!("{x:.6}"));
    for row in &report.cycles {
        for tail in &row.storage_tails {
            let operation = match tail.key {
                "latency_read_4k.p99" => "Read",
                "latency_write_4k.p99" => "Write",
                name => name,
            };
            html.push_str(&format!(
                "<tr><th>{}</th><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                row.cycle, escape(operation), ms(tail.p50_ms), ms(tail.p95_ms),
                ms(tail.p99_ms), ms(tail.p999_ms), tail.synchronous_jobs, tail.operations_per_repetition,
                tail.p99_rank, tail.positions_above_rank,
            ));
        }
    }
    html.push_str("</tbody></table></div></details>");
}

fn render_cycle_dips(html: &mut String, d: &crate::CycleDips) {
    let affected = d.affected();
    html.push_str(&format!(
        "<h3>Performance dips by cycle</h3>
        <p>{} of {} checked series fell below {:.0}% of their opening level at least once.
        The baseline is the median of the first {} complete cycles. Each later complete cycle
        is compared separately, inverting the ratio for lower-is-better metrics.
        Up to {} later cycles were available. Missing cycles and absent values end a streak.
        These observations do not change the score.</p>",
        affected.len(),
        d.rows.len(),
        d.threshold * 100.,
        d.opening_cycles,
        d.later_cycles
    ));
    if affected.is_empty() {
        return;
    }
    html.push_str(
        r#"<p>Each count refers to cycles. Compare a low median with the number of cycles in which
        any or all measured repetitions fell below the same threshold. Warm-ups are excluded.</p>
        <div class="scroll" role="group" tabindex="0" aria-label="Performance dips by cycle">
        <table class="metrics"><thead><tr><th>Metric</th><th>Median below / checked</th>
        <th>Any rep below</th><th>All reps below</th><th>Lowest performance</th><th>Cycle at low</th><th>Longest streak</th>
        </tr></thead><tbody>"#,
    );
    for row in affected {
        let Some(range) = row.longest else { continue };
        let span = if range.first == range.last {
            format!("1 at cycle {}", range.first)
        } else {
            let n = u64::from(range.last) + 1 - u64::from(range.first);
            format!("{n} at cycles {}–{}", range.first, range.last)
        };
        let label = if row.includes_degraded {
            " · includes degraded cycles"
        } else {
            ""
        };
        html.push_str(&format!(
            "<tr><td><code>{1}</code>{label}</td><td>{2} / {3}</td><td>{5}</td><td>{6}</td><td>{4}</td>
            <td><a href=\"#cycle-{0}\" aria-label=\"Go to measurements for cycle {0}\">{0}</a></td><td>{span}</td></tr>",
            row.worst_cycle,
            escape(&row.key),
            row.below,
            row.checked,
            escape(&row.low_percent()),
            row.any_rep_below,
            row.all_reps_below
        ));
    }
    html.push_str("</tbody></table></div>");
}

fn render_sensitivity(html: &mut String, report: &crate::PerformanceDiagnostics) {
    use darcbench_scoring::sustained::RETENTION_FLOOR;

    let Some(aggregate) = report.aggregate_retention else {
        return;
    };
    let mut omitted = report
        .metrics
        .iter()
        .filter_map(|metric| Some((&metric.key, metric.aggregate_without_metric?)))
        .peekable();
    if omitted.peek().is_none() {
        return;
    }
    html.push_str(&format!(
        "<p>Aggregate retention was {:.2}%. The sensitivity check holds the cycles fixed
        and omits one metric at a time from the geometric mean. A change across the {:.0}%
        threshold identifies an influential measurement. It gives no reason to discard it.
        See each estimate in the metric table.</p>",
        100.0 * aggregate,
        100.0 * RETENTION_FLOOR
    ));
    for (key, value) in omitted {
        // Ignore a possible last-bit difference from subtracting a log term.
        if (value < RETENTION_FLOOR) != (aggregate < RETENTION_FLOOR)
            && (value - RETENTION_FLOOR).abs() > 1e-12
        {
            html.push_str(&format!(
                "<p><strong>Sensitive to <code>{}</code>.</strong> Without this metric the aggregate would be {:.2}%.</p>",
                escape(key), 100.0 * value
            ));
        }
    }
}

fn render_variation(html: &mut String, v: &darcbench_scoring::Variation) {
    let pct = |cv: f64| escape(&score_notes::cv(cv)).into_owned();
    html.push_str(&format!(
        r#"<section><h2>Variation by category</h2>
        <p>Each coefficient of variation (CV) describes one series of repetitions.
        The stability calculation uses the median of available CVs from eligible metrics in
        cycle {}. It gives each metric one vote. The peak columns include every cycle,
        even a partial cycle. These figures do not measure changes in speed between cycles.</p>
        <div class="scroll" role="group" tabindex="0" aria-label="Variation by category"><table class="metrics"><thead><tr>
        <th>Category</th><th>Used for stability</th><th>CVs / present</th>
        <th>Median CV</th><th>Peak CV</th><th>Cycle at peak</th><th>Metric at peak</th>
        </tr></thead><tbody>"#,
        v.scored_cycle
    ));
    for row in &v.categories {
        let median = row.median_cv.map_or_else(|| "Unavailable".into(), pct);
        let eligibility = match (row.included_in_stability, row.with_cv) {
            (false, _) => "Excluded",
            (true, 0) => "No observations",
            (true, _) => "Yes",
        };
        html.push_str(&format!(
            "<tr><th scope=\"row\">{}</th><td>{eligibility}</td><td>{}/{}</td><td>{median}</td>",
            row.category.key(),
            row.with_cv,
            row.present
        ));
        if let Some(peak) = &row.peak {
            html.push_str(&format!(
                "<td>{}</td><td>{}</td><td><code>{}</code>{}{}</td>",
                pct(peak.cv),
                peak.cycle,
                escape(&peak.key),
                if peak.degraded { " · degraded" } else { "" },
                if peak.summary_only {
                    " · summary only"
                } else {
                    ""
                }
            ));
        } else {
            html.push_str("<td colspan=\"3\">Unavailable</td>");
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table></div></section>");
}

fn render_diagnostics(html: &mut String, report: &crate::PerformanceDiagnostics) {
    if !report.interrupted_attempts.is_empty() {
        html.push_str("<section><h2>Interrupted attempts</h2><p>Retained observations only. These attempts contribute no metrics or scores.</p>");
        for row in &report.interrupted_attempts {
            html.push_str(&format!(
                "<h3>Cycle {} &middot; {:?}</h3><ul>",
                row.cycle, row.status
            ));
            for line in row.lines() {
                html.push_str(&format!("<li>{}</li>", escape(&line)));
            }
            html.push_str("</ul>");
        }
        html.push_str("</section>");
    }
    let retention = |value: Option<f64>| {
        value
            .map(|r| format!("{:.0}%", 100.0 * r))
            .unwrap_or_else(|| "Unavailable".into())
    };
    let factor = |value: Option<f64>| {
        value
            .map(|r| format!("{r:.2}×"))
            .unwrap_or_else(|| "—".into())
    };
    let fraction = |a: usize, b: usize| {
        if b == 0 {
            "—".to_string()
        } else {
            format!("{a}/{b}")
        }
    };
    html.push_str(
        r#"<section><h2>Performance over time</h2>
        <p>Retention below 100% means lower performance in the closing window. The category median
        gives each comparable metric equal weight. The lowest retention shows a loss
        that the median can hide. These observations do not change the score.</p>"#,
    );
    if report.across_cycles {
        if report
            .metrics
            .iter()
            .any(|m| m.cycle_windows.as_ref().is_some_and(|w| !w.complete()))
        {
            html.push_str("<p><strong>Incomplete metric windows.</strong> At least one complete cycle lacks a usable metric in the opening or closing window. Its retention, aggregate retention and sensitivity are withheld. Other metrics retain their own comparisons. The signed score card is unchanged.</p>");
        }
        let comparison = report.retention_cycles.map_or_else(
            || "No complete-cycle comparison is available.".to_string(),
            |n| {
                let width = darcbench_scoring::sustained::retention_window_width(n);
                format!("Retention compares medians over the first {width} and last {width} of {n} complete cycles.")
            },
        );
        html.push_str(&format!(
            "<p>{comparison} Spread uses measured cycle medians, including observations from partial cycles.
            Coverage counts observed medians across {} recorded cycles. The separate first-to-last comparison
            uses only two complete cycles. A transient change can affect it without moving either window median.
            Cycle numbers start at zero.</p>", report.observed_cycles
        ));
        html.push_str(&format!("<p>Within-cycle retention compares the opening and closing repetitions
            of each available cycle, including measured work in partial cycles. Each comparison needs at
            least five usable observations and fully observed windows of one third of the attempts,
            rounded down with a minimum of two. Each cycle has equal weight. Counts below {:.0}%
            describe the observations. They cannot establish a cause or a lasting loss.</p>",
            darcbench_scoring::sustained::RETENTION_FLOOR * 100.0));
    } else {
        html.push_str("<p>Short-run retention compares medians over the first and last thirds of measured attempts, with at least two attempts per window. It requires five usable observations overall and every attempt in both windows to succeed. It cannot establish sustained capacity.</p>");
    }
    if let Some(dips) = &report.cycle_dips {
        render_cycle_dips(html, dips);
    }
    render_sensitivity(html, report);
    render_cpu_scaling(html, report);
    render_memory_plan(html, report);
    render_write_windows(html, report);
    render_tail_depth(html, report);
    render_storage_calibration(html, report);
    render_web_capacity(html, report);
    render_web_latency(html, report);
    render_pgbench(html, report);
    for module in &report.missing_modules {
        html.push_str(&format!(
            "<p>No measurements available for <code>{}</code>.</p>",
            escape(module)
        ));
    }
    let mut exceptions = report
        .cycles
        .iter()
        .filter(|row| {
            !row.missing_modules.is_empty()
                || !row.external_load_modules.is_empty()
                || !row.failed_modules.is_empty()
                || !row.cancelled_modules.is_empty()
        })
        .peekable();
    if exceptions.peek().is_some() {
        let names = |modules: &[String]| {
            if modules.is_empty() {
                "—".into()
            } else {
                escape(&modules.join(", ")).into_owned()
            }
        };
        html.push_str(
            r#"<h3>Attempts to review</h3>
            <p>Cycle numbers start at zero. A cycle can cover the scoring model's
            observed modules even if a requested module never returned measurements.
            The residual CPU column records load warnings. Unavailable readings cannot
            rule out contention.</p>
            <div class="scroll" role="group" tabindex="0" aria-label="Attempts to review"><table class="metrics"><thead><tr><th>Cycle</th>
            <th>Observed set complete</th><th>Without results</th><th>Failed</th>
            <th>Cancelled</th><th>Residual CPU warnings</th></tr></thead><tbody>"#,
        );
        for row in exceptions {
            html.push_str(&format!(
                "<tr><th>{}</th><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                row.cycle,
                if row.complete_for_retention {
                    "Yes"
                } else {
                    "No"
                },
                names(&row.missing_modules),
                names(&row.failed_modules),
                names(&row.cancelled_modules),
                names(&row.external_load_modules),
            ));
        }
        html.push_str("</tbody></table></div>");
    }
    if !report.categories.is_empty() {
        html.push_str(
            r#"<div class="scroll" role="group" tabindex="0" aria-label="Performance by category"><table class="metrics"><thead><tr>
            <th>Category</th><th>Compared</th><th>Median retained</th>
            <th>Lowest retained</th><th>Metric at minimum</th><th>Spread signals / checked</th>
            </tr></thead><tbody>"#,
        );
        for category in &report.categories {
            html.push_str(&format!(
                "<tr><th>{}</th><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                category.category.key(),
                fraction(category.compared_metrics, category.metric_count),
                retention(category.median_retention),
                retention(category.worst_retention),
                escape(category.worst_metric.as_deref().unwrap_or("—")),
                fraction(category.spread_signals, category.screened_metrics)
            ));
        }
        html.push_str("</tbody></table></div>");
    }
    if !report.metrics.is_empty() {
        html.push_str(
            r#"<p class="note">Exploratory screens use uncalibrated thresholds.
            With at least five observations, a middle range of 1.25× or more, or two
            separated bands, warrants inspection. Neither establishes a cause or a
            distribution. A dash indicates insufficient data.</p>
            <details><summary>View each metric and its evidence</summary>
            <p class="note">Range divides the highest value by the lowest. Middle range drops
            a quarter from each end by rank, rounded down. Adjacent change is the median
            larger-to-smaller ratio for consecutive observations. Each separated band
            contains at least a quarter of the observations and spans at most 1.15×.
            The gap between bands must reach 1.25×. Metrics without a source-model
            anchor remain visible here and are excluded from category summaries.</p>
            <div class="scroll" role="group" tabindex="0" aria-label="Metric evidence"><table class="metrics"><thead><tr><th>Metric</th>
            <th>Observations</th><th>Retained</th><th>Range</th><th>Middle range</th>
            <th>Adjacent change</th><th>Observations to review</th></tr></thead><tbody>"#,
        );
        for metric in &report.metrics {
            let spread = metric.spread.as_ref();
            let mut notes = Vec::new();
            if !metric.consistent_series {
                notes.push("Comparison unavailable".to_string());
            }
            if metric.category.is_none() {
                notes.push("Outside category summaries".into());
            }
            if let Some(pattern) = spread.and_then(|s| s.separation) {
                notes.push(match pattern {
                    crate::Separation::SingleTransition => "Separated bands, one transition".into(),
                    crate::Separation::RepeatedSwitches => {
                        "Separated bands, repeated switches".into()
                    }
                });
            } else if spread.is_some_and(|s| s.needs_review()) {
                notes.push("Wide middle range".into());
            } else if metric.observations < 5 {
                notes.push("Too few observations for the spread screen".into());
            }
            if report.across_cycles {
                if let Some(w) = metric.cycle_windows.as_ref().filter(|w| !w.complete()) {
                    notes.push(format!(
                        "Metric coverage in opening and closing cycles {} and {}",
                        fraction(w.opening_successes, w.width),
                        fraction(w.closing_successes, w.width)
                    ));
                }
                if let Some(value) = metric.aggregate_without_metric {
                    notes.push(format!(
                        "Aggregate without this metric {:.2}%",
                        value * 100.0
                    ));
                }
                notes.push(format!(
                    "Within-cycle signals / checked {}",
                    fraction(metric.within_cycle_signals, metric.within_cycles_checked)
                ));
                if let Some(r) = &metric.within_cycle_retention {
                    notes.push(format!(
                        "Within-cycle retention median {:.1}%, range {:.1}% to {:.1}%, below {:.0}% in {} cycles",
                        r.median * 100.0, r.minimum * 100.0, r.maximum * 100.0,
                        darcbench_scoring::sustained::RETENTION_FLOOR * 100.0,
                        fraction(r.below_floor, r.compared_cycles)
                    ));
                }
            }
            if metric.degraded_cycles > 0 {
                notes.push(format!(
                    "Degraded module results {}",
                    metric.degraded_cycles
                ));
            }
            if metric.summary_only_series > 0 {
                notes.push(format!(
                    "Summary only on {} occasions",
                    metric.summary_only_series
                ));
            }
            if metric.failed_samples > 0 {
                notes.push(format!("Excluded attempts {}", metric.failed_samples));
            }
            if let Some(w) = metric
                .short_windows
                .as_ref()
                .filter(|_| metric.failed_samples > 0)
            {
                notes.push(format!(
                    "Usable attempts in opening and closing windows {} and {}",
                    fraction(w.opening_successes, w.width),
                    fraction(w.closing_successes, w.width)
                ));
            }
            if metric.unlocated_failures > 0 {
                notes.push(format!(
                    "{} failure positions unknown",
                    metric.unlocated_failures
                ));
            }
            if let Some(pair) = &metric.before_first_complete {
                notes.push(format!(
                    "Earlier partial to first complete cycle ({} to {}) {:.1}%",
                    pair.opening_cycle,
                    pair.closing_cycle,
                    pair.ratio * 100.0
                ));
            }
            if let Some(pair) = &metric.complete_endpoints {
                notes.push(format!(
                    "First to last complete cycle ({} to {}) {:.1}%",
                    pair.opening_cycle,
                    pair.closing_cycle,
                    pair.ratio * 100.0
                ));
            }
            if let Some((cycle, ratio)) = metric.after_scored_cycle {
                notes.push(format!(
                    "Later observation in cycle {cycle} at {:.1}% of the scored cycle",
                    ratio * 100.0
                ));
            }
            if notes.is_empty() {
                notes.push("No screen triggered".into());
            }
            let count = if report.across_cycles {
                fraction(metric.observations, report.observed_cycles)
            } else {
                metric.observations.to_string()
            };
            html.push_str(&format!(
                "<tr><th>{}</th><td>{count}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                diagnostic_key(&metric.key),
                retention(metric.retention),
                factor(spread.map(|s| s.full_ratio)),
                factor(spread.and_then(|s| s.middle_ratio)),
                factor(spread.and_then(|s| s.adjacent_ratio)),
                escape(&notes.join(" · "))
            ));
        }
        html.push_str("</tbody></table></div></details>");
    }
    html.push_str("</section>");
}

const HEAD: &str = concat!(
    r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="referrer" content="no-referrer">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<title>DARCBench report</title>
<style>
"#,
    include_str!("html/report.css"),
    "</style></head><body>"
);

const FOOT: &str = r#"<footer>
Generated by DARCBench &mdash; Tombatossals Softworks LLC.
Raw measurements in this report are reproducible from the accompanying
<code>bundle.json</code>; scores are derived and can be recomputed from it.
</footer></body></html>"#;

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::bundle::{BundleMeta, RunRecord, TelemetrySummary};
    use darcbench_inventory::Inventory;
    use darcbench_protocol::{Profile, RunId, RunState, Verdict};

    fn bundle() -> Bundle {
        let now = darcbench_protocol::Timestamp::now();
        let inventory = Inventory::collect();
        Bundle {
            meta: BundleMeta::new("0.1.0-test"),
            run: RunRecord {
                workload_profile: None,
                cycle_target_minutes: None,
                run_id: RunId::try_new().expect("id"),
                profile: Profile::Quick,
                state: RunState::Completed,
                started_at: now,
                finished_at: now,
                duration_ms: 1234,
                modules: vec![],
                environment_digest: "sha256:aa".into(),
                events_digest: "sha256:bb".into(),
                event_count: 7,
                stopped_because: None,
                guards_not_enforced: vec![],
                comparability_not_recorded: vec![],
            },
            environment: inventory,
            modules: vec![],
            scores: darcbench_scoring::ScoringModel::current().score_run(Profile::Quick, &[]),
            verdict: Verdict {
                state: ResultState::Partial,
                reasons: vec![],
                validator_version: "dbv/0.1.0".into(),
            },
            telemetry: TelemetrySummary::default(),
            sustained_diagnosis: None,
            signature: None,
        }
    }

    #[test]
    fn escaping_neutralises_html_and_attribute_injection() {
        assert_eq!(
            escape("<script>alert(1)</script>"),
            "&lt;script&gt;alert(1)&lt;/script&gt;"
        );
        assert_eq!(escape(r#"" onload="x"#), "&quot; onload=&quot;x");
        assert_eq!(escape("a & b"), "a &amp; b");
        assert_eq!(escape("it's"), "it&#x27;s");
    }

    #[test]
    fn memory_visibility_does_not_override_the_tightest_constraint() {
        let mut b = bundle();
        b.environment.gaps.clear();
        b.environment.memory.total_bytes = 8 << 30;
        b.environment.memory.available_bytes = 6 << 30;
        b.environment.platform.cgroup_mem_unresolved = false;
        b.environment.platform.cgroup_mem_limit_bytes = Some(256 << 20);
        b.environment.platform.cgroup_mem_available_bytes = Some(128 << 20).into();
        let html = render(&b);
        for fact in [
            "visible RAM</th><td>8.0 GiB",
            "cgroup RAM cap</th><td>256.0 MiB",
            "RAM headroom</th><td>128.0 MiB",
        ] {
            assert!(html.contains(fact), "{fact}");
        }
        b.environment.platform.cgroup_mem_available_bytes = None.into();
        assert!(render(&b).contains("RAM headroom</th><td>unavailable"));
    }

    #[test]
    fn quota_visibility_never_relabels_the_worker_count_as_hardware() {
        let mut b = historical();
        b.environment.cpu.logical_cpus = 1;
        b.environment.cpu.affinity_cpu_count = Some(8);
        b.environment.cpu.proc_stat_cpu_count = Some(64);
        b.environment.platform.cgroup_cpu_limit = Some(0.001);
        let html = render(&b);
        for fact in [
            "Worker limit</th><td>1",
            "Allowed logical CPUs</th><td>8",
            "System CPU counters</th><td>64",
            "cgroup CPU limit</th><td>0.001 CPU",
        ] {
            assert!(html.contains(fact), "missing {fact}");
        }
        assert!(!html.contains("1 logical /"));
        b.environment.platform.cgroup_cpu_limit = None;
        b.environment.platform.cgroup_cpu_budgets = None;
        assert!(render(&b).contains("cgroup CPU limit</th><td>not recorded"));
        b.environment.platform.cgroup_cpu_budgets = Some(Vec::new());
        assert!(render(&b).contains("cgroup CPU limit</th><td>no visible limit"));
        b.environment.platform.cgroup_cpu_budgets = None;
        b.environment.gaps.push(darcbench_inventory::Gap {
            field: "platform.cgroup_cpu_limit".into(),
            reason: "unreadable controller".into(),
        });
        assert!(render(&b).contains("cgroup CPU limit</th><td>unresolved"));
    }

    #[test]
    fn system_peaks_separate_no_samples_legacy_partial_and_measured_zeroes() {
        let mut b = bundle();
        let html = render(&b);
        for label in ["load1", "visible memory used", "visible swap used"] {
            assert!(html.contains(&format!("Peak {label}</th><td>unavailable</td>")));
        }
        b.telemetry.samples = 2;
        assert!(render(&b).contains("Peak load1</th><td>0.00 (coverage unknown)"));
        b.telemetry.procfs_samples = Some(crate::bundle::ProcfsSamples {
            load1: 2,
            memory: 0,
            swap: 1,
        });
        let html = render(&b);
        assert!(html.contains("Peak load1</th><td>0.00</td>"));
        assert!(html.contains("Peak visible memory used</th><td>unavailable"));
        assert!(html.contains("Peak visible swap used</th><td>0 B (1/2 ticks)"));
        b.telemetry.swap_used_bytes_max = 4096;
        assert!(render(&b).contains("Peak visible swap used</th><td>4 KiB"));
    }

    #[test]
    fn agent_rss_distinguishes_a_missing_endpoint_from_zero() {
        let mut b = bundle();
        assert!(render(&b).contains("Agent resident memory</th><td>unavailable"));
        let rss = |n| darcbench_inventory::TelemetrySnapshot {
            agent_rss_bytes: n,
            ..Default::default()
        };
        b.telemetry =
            TelemetrySummary::from_samples(&[rss(None), rss(Some(8192)), rss(Some(4096))]);
        let html = render(&b);
        assert!(html.contains("First tick unavailable, last tick 4 KiB"));
        assert!(html.contains("Observed range 4 KiB to 8 KiB (2/3 ticks)"));
    }

    #[test]
    fn core_only_source_and_alarm_survive_a_missing_margin() {
        let mut b = bundle();
        assert!(!render(&b).contains("No package reading"));
        b.telemetry = TelemetrySummary::from_samples(&[darcbench_inventory::TelemetrySnapshot {
            cpu_critical_margin_partial: true,
            cpu_core_coverage: Some(darcbench_protocol::events::CoreCoverage {
                channels: 12,
                alarm: true,
                at_max: false,
            }),
            ..Default::default()
        }]);
        let html = render(&b);
        assert!(html.contains("12 core channels. No package reading."));
        assert!(html.contains("Critical alarm reported."));
        assert!(html.contains("Incomplete sensor coverage."));
        assert!(!html.contains("Core cooling limit reached."));
    }

    #[test]
    fn residual_cpu_includes_unattributed_benchmark_work() {
        let mut b = bundle();
        b.telemetry =
            crate::TelemetrySummary::from_samples(&[darcbench_inventory::TelemetrySnapshot {
                cpu_busy_pct: 100.0,
                cpu_external_busy_pct: 100.0,
                ..Default::default()
            }]);
        let html = render(&b);
        assert!(html.contains("Peak residual CPU"));
        assert!(html.contains("100.0% of visible CPU capacity"));
        assert!(html.contains("benchmark containers"));
        assert!(!html.contains("CPU used by other work"));
    }

    #[test]
    fn elapsed_budget_and_escaped_limits_precede_verification_even_without_scores() {
        let mut b = bundle();
        b.run.duration_ms = 168_447;
        b.run.profile = darcbench_protocol::Profile::Custom;
        b.run.workload_profile = Some(darcbench_protocol::Profile::Endurance);
        b.run.cycle_target_minutes = Some(3);
        b.run.guards_not_enforced = vec!["<script>disabled</script>".into()];
        b.run.stopped_because = Some("A & B".into());
        let html = render(&b);
        let (before, after) = html.split_once("<h2>Local verification").unwrap();
        assert!(before.contains("Scores withheld"));
        for s in [
            "Workload</span> endurance",
            "Elapsed</span> 168.447 s",
            "3 min requested, 11.553 s below target",
            "&lt;script&gt;disabled&lt;/script&gt;",
            "A &amp; B",
        ] {
            assert!(before.contains(s), "missing {s}");
            assert!(!after.contains(s), "duplicate {s}");
        }
        assert!(!html.contains("<script>"));
        b.run.cycle_target_minutes = None;
        assert!(!render(&b).contains("Endurance timing."));
    }

    #[test]
    fn report_is_self_contained() {
        let html = render(&bundle());
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.ends_with("</html>"));
        for forbidden in ["http://", "https://", "//cdn", "<script"] {
            assert!(
                !html.contains(forbidden),
                "report must not reference `{forbidden}`; reports are opened offline and must \
                 not phone home"
            );
        }
    }

    #[test]
    fn uncalibrated_status_is_stated_prominently() {
        let html = render(&historical());
        assert!(html.contains("Provisional scores"));
        assert!(html.contains("has not yet been calibrated"));
    }

    #[test]
    fn report_tables_have_named_keyboard_scrollers_and_a_print_layout() {
        let html = render(&historical());
        let tables = html.matches("<thead>").count();
        assert!(tables > 0);
        assert_eq!(
            html.matches(r#"<div class="scroll" role="group" tabindex="0" aria-label=""#)
                .count(),
            tables
        );
        assert_eq!(html.matches("</table></div>").count(), tables);
        assert!(html.contains("@media print") && html.contains("@page"));
        assert!(html.contains("default-src 'none'") && !html.contains("<script"));
        for key in [
            "storage.mixed/random_write_4k.qd16",
            "</th><script>bad()</script>",
        ] {
            let cell = diagnostic_key(key);
            assert_eq!(cell.replace("<wbr>", ""), escape(key));
            assert!(!cell.contains("<script>"));
        }
    }

    fn historical() -> Bundle {
        serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .expect("signed Deep run")
    }

    #[test]
    fn dips_keep_their_coverage_and_escape_displayed_keys_and_percentages() {
        let mut d = crate::CycleDips {
            opening_cycles: 3,
            later_cycles: 6,
            threshold: 0.95,
            rows: vec![crate::DipSeries {
                key: "memory.bandwidth/<private>".into(),
                opening_median: 100.,
                checked: 5,
                below: 2,
                any_rep_below: 4,
                all_reps_below: 1,
                longest: Some(crate::CycleRange { first: 5, last: 6 }),
                worst_cycle: 6,
                worst_ratio: 0.949999,
                includes_degraded: true,
            }],
        };
        let mut html = String::new();
        render_cycle_dips(&mut html, &d);
        for expected in [
            "&lt;private&gt;",
            "&lt;95.00%",
            "2 / 5</td><td>4</td><td>1</td>",
            "2 at cycles 5–6",
            "href=\"#cycle-6\"",
            "includes degraded cycles",
            "tabindex=\"0\"",
            "</tbody></table></div>",
        ] {
            assert!(html.contains(expected), "{expected}");
        }
        assert!(!html.contains("<private>"));
        d.rows[0].below = 0;
        d.rows[0].all_reps_below = 0;
        d.rows[0].longest = None;
        d.rows[0].worst_ratio = 1.0;
        html.clear();
        render_cycle_dips(&mut html, &d);
        assert!(html.contains("0 of 1 checked series"));
        assert!(!html.contains("<table"));
    }

    #[test]
    fn variation_separates_the_scored_median_from_peaks_and_escapes_names() {
        let b = historical();
        let mut v = crate::performance_diagnostics(&b).variation.unwrap();
        assert_eq!(v.median_cv, b.scores.median_cv);
        let row = &mut v.categories[0];
        row.median_cv = Some(0.00001);
        row.peak = Some(darcbench_scoring::PeakVariation {
            cycle: 91,
            key: "<peak>".into(),
            cv: 0.28,
            degraded: true,
            summary_only: true,
        });
        let mut html = String::new();
        render_variation(&mut html, &v);
        assert!(html.contains("28.00%</td><td>91"));
        assert!(html.contains("&lt;0.01%"));
        assert!(html.contains("&lt;peak&gt;</code> · degraded · summary only"));
        assert!(!html.contains("<peak>"));
        assert!(render(&b).contains("Variation by category"));
    }

    #[test]
    fn current_reports_distinguish_missing_applications_from_a_zero_score() {
        let mut bundle = historical();
        assert!(!render(&bundle).contains("Insufficient evidence to score"));
        bundle.scores = darcbench_scoring::ScoringModel::current()
            .score_run(bundle.run.profile, &bundle.modules);
        let mut html = String::new();
        render_score_cards(&mut html, &bundle, ResultState::Partial, None);
        assert!(html.contains("Insufficient evidence to score WordPress Hosting"));
        assert!(html.contains("non-standard total"));
        assert!(html.contains("Diagnostic only · excluded from Total"));
    }

    #[test]
    fn a_complete_basket_can_still_be_a_partial_deep_run() {
        let html = render(&historical());
        assert!(html.contains("<code>dbs/0.1.0-dev</code>"));
        assert!(!html.contains("dbs/0.2.0-dev"));
        assert!(html.contains("Standard categories 5/5"));
        assert!(html.contains("6 incomplete attempts"));
        assert!(html.contains("nominal 26% · mean weight 30.95%"));
        assert!(html.contains("nominal 8% · mean weight 9.52%"));
        assert!(html.contains("nominal 18% · mean weight 21.43%"));
        assert!(html.contains("median CV 0.41% · factor ×0.9979"));
        assert!(!html.contains("standard profile"));
        assert!(html.contains("Partial"));
        assert!(html.contains("&middot; valid &middot;"));
        assert!(html.contains("Summary only"));
        assert!(html.contains("0 contracts checked, 5 unknown"));
        assert!(html.contains("Samples retained"));
        assert!(html.contains("Median interval"));
        assert!(html.contains("Older bundles used an approximation"));
        assert!(!html.contains("95% CI"));
    }

    #[test]
    fn missing_variance_is_distinct_from_a_real_cv_at_the_midpoint() {
        let render = |bundle: &Bundle| {
            let mut html = String::new();
            render_score_cards(&mut html, bundle, ResultState::Partial, None);
            html
        };
        let mut b = bundle();
        let empty = render(&b);
        assert!(empty.contains("No stability estimate"));
        assert!(!empty.contains("factor ×0.9500"));
        assert!(!empty.contains(">500</div>"));
        b.scores.total = Some(950.0);
        let fallback = render(&b);
        assert!(fallback.contains("No stability estimate · default factor ×0.9500"));
        assert!(!fallback.contains(">500</div>"));
        b.scores.median_cv = Some(0.10);
        let observed = render(&b);
        assert!(observed.contains("median CV 10.00% · factor ×0.9500"));
        assert!(observed.contains(">500</div>"));
    }

    #[test]
    fn calibration_shows_the_last_group_and_retains_the_projection_before_the_floor() {
        use crate::evidence::io_tests::{bound_storage, quick_bundle, storage_v4};
        let mut m = storage_v4();
        m.context["io_counts"]["random_write_4k.qd1"]["probe_elapsed_ns"][0] =
            serde_json::json!(1_600_000_000);
        let report = crate::performance_diagnostics(&quick_bundle(m));
        let rows = &report.cycles[0].storage_calibration;
        assert_eq!(rows.len(), 8);
        let write = &rows[4];
        assert_eq!(write.key, "random_write_4k.qd1");
        assert_eq!(write.setup_ns, 1_729_000_000);
        assert_eq!(write.projected_operations, 50);
        assert_eq!(write.operations_per_repetition, 100);
        let mut html = String::new();
        render_storage_calibration(&mut html, &report);
        assert!(html.contains("1600.000000 / 64.000000 / 64.000000"));
        assert!(html.contains("<td>50</td><td>100</td><td>100 for p99</td>"));
        html.clear();
        let old = crate::performance_diagnostics(&quick_bundle(bound_storage(100)));
        render_storage_calibration(&mut html, &old);
        assert!(html.is_empty());
        assert!(serde_json::to_value(&old.cycles[0])
            .unwrap()
            .get("storage_calibration")
            .is_none());
    }

    #[test]
    fn quick_storage_uses_separate_labels_and_preserves_threshold_crossings() {
        use crate::evidence::io_tests::{bound_storage, quick_bundle};
        let mut report = crate::performance_diagnostics(&quick_bundle(bound_storage(100)));
        let rows = &mut report.cycles[0].storage_write_windows;
        rows.truncate(1);
        rows[0].key = "<write>".into();
        rows[0].workload_ratio = 0.69999;
        rows[0].diagnostic_ratio = 1.00001;
        rows[0].opposite_directions = true;
        rows[0].threshold_disagreement = true;
        let mut html = String::new();
        render_write_windows(&mut html, &report);
        for expected in [
            "Workload (1 per end)",
            "Diagnostic (2 per end)",
            "&lt;write&gt;",
            "69.999%",
            "100.001%",
            "Opposite trends and different sides of 70%",
        ] {
            assert!(html.contains(expected), "missing {expected}");
        }
        report.cycles[0].storage_write_windows.clear();
        html.clear();
        render_write_windows(&mut html, &report);
        assert!(html.is_empty());
    }

    #[test]
    fn the_report_distinguishes_p99_positions_from_strictly_slower_operations() {
        let mut b = historical();
        let storage = crate::evidence::io_tests::storage_fixture;
        b.modules = vec![storage(199), storage(200)];
        b.modules[1].cycle = 1;
        b.run.modules = vec![b.modules[0].module.clone()];
        let mut report = crate::performance_diagnostics(&b);
        let mut html = String::new();
        render_diagnostics(&mut html, &report);
        assert!(html.contains("Sample sizes changed between cycles"));
        assert!(html.contains("199</td><td>198</td><td>1</td>"));
        assert!(html.contains("200</td><td>198</td><td>2</td>"));
        assert!(html.contains("tied values"));
        report.metrics[0].key = "<untrusted>".into();
        report.aggregate_retention = Some(0.93);
        report.metrics[0].aggregate_without_metric = Some(1.0);
        report.metrics[0].complete_endpoints = Some(crate::reliability::EndpointComparison {
            opening_cycle: 0,
            closing_cycle: 14,
            opening_value: 200.0,
            closing_value: 30.0,
            ratio: 0.15,
        });
        html.clear();
        render_diagnostics(&mut html, &report);
        assert!(html.contains("Sensitive to <code>&lt;untrusted&gt;</code>"));
        assert!(!html.contains("<untrusted>"));
        assert!(html.contains("the aggregate would be 100.00%"));
        assert!(html.contains("First to last complete cycle (0 to 14) 15.0%"));
        b.modules.pop();
        html.clear();
        render_diagnostics(&mut html, &crate::performance_diagnostics(&b));
        assert!(!html.contains("Sample sizes changed"));
        assert!(!html.contains("Aggregate without"));
        b.modules = vec![crate::evidence::io_tests::quantile_fixture(1000)];
        html.clear();
        render_diagnostics(&mut html, &crate::performance_diagnostics(&b));
        assert!(html.contains(
            "<td>Read</td><td>0.020000</td><td>0.040000</td><td>0.060000</td><td>0.080000</td>"
        ));
    }

    #[test]
    fn cpu_scaling_explains_its_measurement_and_limits_once() {
        use crate::evidence::{contract_tests::cpu_fixture, io_tests::quick_bundle};
        let table = |b: &Bundle| {
            let mut html = String::new();
            render_cpu_scaling(&mut html, &crate::performance_diagnostics(b));
            html
        };
        let html = table(&quick_bundle(cpu_fixture("4.0.0")));
        assert_eq!(html.matches("CPU parallel scaling").count(), 1);
        assert_eq!(html.matches("scope=\"row\"").count(), 5);
        assert!(html.contains("8 logical workers versus one"));
        assert!(html.contains("integer_sort"));
        assert!(html.contains("One replacement per series"));
        assert!(html.contains("no confidence level"));
        assert!(table(&quick_bundle(cpu_fixture("3.0.0"))).is_empty());
        let mut d = crate::performance_diagnostics(&quick_bundle(cpu_fixture("4.0.0")));
        let k = &mut d.cpu_scaling.as_mut().unwrap().kernels[0];
        k.speedup = 1.00002;
        k.min_speedup = k.speedup;
        k.max_speedup = k.speedup;
        k.speedup_after_one_replacement = [0.99999, 1.00003];
        let mut narrow = String::new();
        render_cpu_scaling(&mut narrow, &d);
        assert!(narrow.contains("<td>1.00002×</td><td>0.99999–1.00003×</td>"));
        for (cores, message) in [(4, "share a core"), (8, "one logical CPU per core")] {
            let cpu = d.cpu_scaling.as_mut().unwrap();
            cpu.degraded_cycles = 1;
            cpu.affinity_topology = Some(darcbench_inventory::cpu::AffinityTopology {
                allowed_cpus: 8,
                reported_cores: cores,
                includes_siblings: cores < 8,
            });
            let mut out = String::new();
            render_cpu_scaling(&mut out, &d);
            assert!(out.contains("Includes 1 degraded CPU"));
            assert!(out.contains("Actual worker placement is unknown."));
            assert!(out.contains(message));
        }
        d.cpu_scaling.as_mut().unwrap().affinity_topology = None;
        let mut unknown = String::new();
        render_cpu_scaling(&mut unknown, &d);
        assert!(!unknown.contains("CPU affinity"));
    }

    #[test]
    fn grouped_measurements_are_complete_accessible_and_preserve_observations() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        use darcbench_protocol::metrics::{ModuleStatus, Warning, WarningCode};

        let mut b = quick_bundle(fixture("cpu.mixed"));
        let source = b.modules.pop().unwrap();
        let render = |b: &Bundle| {
            let mut html = String::new();
            raw::render(&mut html, b);
            html
        };
        for cycle in (0..12).rev() {
            let mut m = source.clone();
            m.cycle = cycle;
            m.warnings.clear();
            b.modules.push(m);
        }
        assert!(!render(&b).contains("<details"));
        let mut extra = b.modules[0].clone();
        extra.cycle = u32::MAX;
        extra.warnings.push(Warning {
            code: WarningCode::HighVariance,
            message: "<script>marker</script>".into(),
            metric_key: None,
        });
        extra.status = ModuleStatus::Degraded;
        b.modules.push(extra);
        let mut parallel = fixture("memory.bandwidth");
        parallel.cycle = 11;
        parallel.warnings.clear();
        b.modules.push(parallel);
        let html = render(&b);
        assert_eq!(html.matches("<details").count(), 2);
        assert_eq!(html.matches("</details>").count(), 2);
        assert_eq!(html.matches("class=\"cycle-group\" open").count(), 1);
        assert!(html.contains("<summary>Cycles 0–11"));
        assert!(html.contains("<summary>Cycle 4294967295"));
        assert!(html.contains("status exceptions 1 · warnings 1"));
        assert_eq!(html.matches("<table").count(), 14);
        assert_eq!(html.matches("id=\"cycle-").count(), 13);
        assert_eq!(html.matches("id=\"cycle-11\"").count(), 1);
        assert_eq!(
            html.matches("class=\"num\"").count(),
            6 * b.modules.iter().map(|m| m.metrics.len()).sum::<usize>()
        );
        assert!(html.contains("&lt;script&gt;marker&lt;/script&gt;"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn combine_memory_plans_only_while_contiguous_and_exactly_equal() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        let b = quick_bundle(fixture("memory.bandwidth"));
        let mut d = crate::performance_diagnostics(&b);
        let row = d.cycles.pop().unwrap();
        for cycle in [0, 1, 2, 3, 4, 8, 9, u32::MAX - 1, u32::MAX] {
            let mut next = row.clone();
            next.cycle = cycle;
            if cycle == 2 {
                next.memory_plan.as_mut().unwrap().single_bytes += 1;
            }
            d.cycles.push(next);
        }
        let mut html = String::new();
        render_memory_plan(&mut html, &d);
        for range in ["0–1", "2", "3–4", "8–9", "4294967294–4294967295"] {
            assert!(html.contains(&format!("<th>{range}</th>")));
        }
        assert_eq!(html.matches("<tr>").count(), 6);
    }

    #[test]
    fn memory_sizes_distinguish_unknown_sharing_from_a_failed_size_check() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        let mut b = quick_bundle(fixture("memory.bandwidth"));
        let table = |b: &Bundle| {
            let mut html = String::new();
            render_memory_plan(&mut html, &crate::performance_diagnostics(b));
            html
        };
        assert!(table(&historical()).contains("No domain check in this version"));
        assert!(table(&b).contains("Incomplete cache coverage"));
        b.modules[0].context["cache_review"] = serde_json::json!({
            "last_level_domains":4, "largest_llc_bytes":8388608, "concurrent_llc_bytes":33554432,
            "largest_l2_bytes":262144, "shared_l2_bytes_per_worker":131072,
            "single_small":false,"multi_small":true,"cache_may_spill":false,
        });
        let html = table(&b);
        assert!(html.contains("<td>4</td><td>8 MiB</td><td>32 MiB</td>"));
        assert!(html.contains(
            "<td>128 KiB</td><td>Small multi working set · Probe equals modeled L2 share</td>"
        ));
        assert!(!html.contains("Incomplete cache coverage"));
        assert!(table(&quick_bundle(fixture("cpu.mixed"))).is_empty());
    }

    #[test]
    fn pgbench_reports_pair_observed_distributions_and_preserve_missing_tails() {
        let mut report = crate::performance_diagnostics(&historical());
        let mut html = String::new();
        render_pgbench(&mut html, &report);
        assert!(html.is_empty());
        let mut row = crate::PgbenchTiming {
            phase: "read",
            clients: 4,
            offered_tps: 200,
            transactions: 100,
            scheduled_us: 1_200_000,
            lag_us: 500_000,
            after_dispatch_us: 700_000,
            reported_lag_ms: 5.,
            tolerance_ms: 5.,
            generator_saturated: false,
            p95: Some(crate::PgbenchP95 {
                scheduled_us: 12_000,
                lag_us: 10_000,
                after_dispatch_us: 12_000,
            }),
        };
        report.cycles[0].pgbench_timing.push(row.clone());
        row.phase = "write";
        row.transactions = 10;
        row.p95 = None;
        row.lag_us = row.scheduled_us - 1;
        row.after_dispatch_us = 1;
        row.reported_lag_ms = 120.;
        row.generator_saturated = true;
        report.cycles[0].pgbench_timing.push(row);
        render_diagnostics(&mut html, &report);
        assert!(html.contains("PostgreSQL dispatch delay"));
        assert!(html.contains("<td>5.000 / 10.000</td><td>7.000 / 12.000</td><td>41.67%</td>"));
        assert!(html.contains("Within tolerance (5.000 ms, limit 5 ms)"));
        assert!(html.contains("Saturated (120.000 ms, limit 5 ms)"));
        assert!(html.contains("<td>&lt;0.001 / —</td><td>&gt;99.99%</td>"));
    }

    #[test]
    fn web_tail_shows_offered_load_successes_and_ties_per_measured_repetition() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        let b = quick_bundle(fixture("web.static"));
        let report = crate::performance_diagnostics(&b);
        let mut html = String::new();
        render_diagnostics(&mut html, &report);
        assert!(html.contains("Web capacity on loopback"));
        assert!(html.contains("4 connections"));
        assert!(html.contains("<td>10000.00</td>"));
        assert_eq!(
            html.matches("<td>5/5</td><td>150.00</td><td>375.00</td>")
                .count(),
            5
        );
        assert!(html.contains("Web latency under load"));
        assert!(html.contains("500.00 requests/s"));
        assert!(html.contains("12.50% of small-object capacity"));
        assert!(html.contains("Only one position"));
        assert_eq!(html.matches("<td>149</td><td>1</td><td>0</td>").count(), 5);
        assert!(!render(&historical()).contains("Web latency under load"));
    }

    #[test]
    fn interrupted_attempt_and_later_observation_are_visible() {
        let mut report = crate::performance_diagnostics(&historical());
        report.across_cycles = true;
        report.metrics[0].cycle_windows = Some(crate::reliability::WindowCoverage {
            width: 2,
            opening_successes: 2,
            closing_successes: 1,
        });
        report.cycles.push(crate::reliability::CycleDiagnostics {
            cycle: 2,
            complete_for_retention: false,
            missing_modules: vec!["web.static".into()],
            cancelled_modules: vec!["web.static".into()],
            failed_modules: Vec::new(),
            external_load_modules: vec!["<test>".into()],
            storage_tails: Vec::new(),
            storage_calibration: Vec::new(),
            storage_write_windows: Vec::new(),
            memory_plan: None,
            web_capacity: None,
            web_latency: None,
            pgbench_timing: vec![],
        });
        report.metrics[0].after_scored_cycle = Some((2, 0.41));
        let mut html = String::new();
        render_diagnostics(&mut html, &report);
        assert!(html.contains("Attempts to review"));
        assert!(html.contains("Incomplete metric windows"));
        assert!(html.contains("Metric coverage in opening and closing cycles 2/2 and 1/2"));
        assert!(html.contains("Later observation in cycle 2 at 41.0% of the scored cycle"));
        assert!(html.contains("<td>web.static</td>"));
        assert!(html.contains("&lt;test&gt;"));
        assert!(!html.contains("<test>"));
    }

    #[test]
    fn tiny_positive_medians_and_narrow_ranges_remain_visible() {
        let mut b = historical();
        let m = &mut b.modules[0].metrics[0];
        m.key = "small.positive".into();
        m.unit = "ms".into();
        m.value = 0.004;
        m.summary = darcbench_protocol::stats::summarize(&[0.004; 7]).unwrap();
        let html = render(&b);
        assert!(html.contains(r#"small.positive</td><td class="num">0.004000</td><td>ms"#));
        assert!(html.contains("0.004000 - 0.004000"));
        let m = &mut b.modules[0].metrics[0];
        m.value = 1.00001;
        m.summary = darcbench_protocol::stats::summarize(&[
            1.0, 1.0, 1.0, 1.00001, 1.00002, 1.00002, 1.00002,
        ])
        .unwrap();
        let html = render(&b);
        assert!(html.contains("1.00000 - 1.00002"));
        assert!(html.contains(r#"small.positive</td><td class="num">1.00001</td>"#));
    }

    #[test]
    fn a_stale_signed_verdict_cannot_hide_missing_samples() {
        let mut b = historical();
        b.modules[0].metrics[0].samples.clear();
        let html = render(&b);
        assert!(html.contains("Invalid result"));
        assert!(html.contains("modules[0].metrics[0].samples"));
        assert!(html.contains("&middot; invalid &middot;"));
        assert!(html.contains("The bundle records Partial"));
        assert!(html.contains("Scores withheld"));
        assert!(!html.contains("DARCBench Total Score"));
    }

    #[test]
    fn even_reproducible_scores_are_withheld_on_cancelled_or_invalid_recordings() {
        let key = crate::AgentKey::generate().unwrap();
        for (state, verdict) in [
            (RunState::Cancelled, ResultState::Partial),
            (RunState::Failed, ResultState::Invalid),
            (RunState::Completed, ResultState::Invalid),
        ] {
            let mut b = historical();
            b.run.state = state;
            b.verdict.state = verdict;
            b.sign(&key).unwrap();
            let check = crate::verify_offline(&b);
            assert_eq!(check.signature_valid, Some(true));
            assert_eq!(check.recomputation_matched, Some(true));
            assert!(b.scores.total.is_some());
            let html = render(&b);
            for keep in ["Scores withheld", "Raw measurements", "Local verification"] {
                assert!(html.contains(keep), "{state:?} missing {keep}");
            }
            for hidden in [
                "DARCBench Total Score",
                "Stability Score",
                "Sustained Performance Score",
                "Provisional scores.",
                "Weak-link cap applied.",
                "derived facet",
            ] {
                assert!(!html.contains(hidden), "{state:?} showed {hidden}");
            }
        }
    }

    #[test]
    fn cycle_and_direction_of_frequency_change_are_explicit() {
        let mut b = historical();
        b.modules[0].cycle = 1;
        b.telemetry.cpu_freq_mhz_first = Some(1000.0);
        b.telemetry.cpu_freq_mhz_last = Some(1100.0);
        let html = render(&b);
        assert!(html.contains("&middot; cycle 1"));
        assert!(html.contains("+10.0% from first to last observation"));
    }

    #[test]
    fn hostile_inventory_strings_cannot_inject_markup() {
        let mut b = bundle();
        b.environment.cpu.model =
            Some("<img src=x onerror=alert(1)>Evil CPU \" onmouseover=\"y".into());
        b.environment.platform.kernel_release = Some("</table><script>bad()</script>".into());
        b.scores.reference_profile = "<script>reference()</script>".into();
        b.scores.scoring_model = "<script>model()</script>".into();
        let html = render(&b);
        assert!(!html.contains("<img src=x"));
        assert!(!html.contains("<script>bad()"));
        assert!(html.contains("&lt;img src=x"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;model()"));
        assert!(html.contains("&lt;script&gt;reference()"));
    }

    /// On a cycling run this is the headline, and a headline that is only in
    /// the JSON has not been reported.
    ///
    /// A machine scoring 900 and keeping 40% of it is a worse buy than one
    /// scoring 700 and keeping all of it. That comparison is only possible if
    /// the retention, the cause and the evidence are all on the page.
    #[test]
    fn a_cycling_run_reports_what_it_retained_and_why() {
        let mut b = crate::evidence::io_tests::comparable_cycles();
        let tail = b
            .modules
            .iter_mut()
            .find(|m| m.cycle == 3 && m.module.id.as_str() == "storage.mixed")
            .unwrap();
        let read = &mut tail.metrics[0];
        assert_eq!(read.key, "sequential_read.qd1");
        for sample in &mut read.samples {
            sample.value = 4.2;
            sample.duration_ms = 1000.0 / sample.value;
        }
        read.value = 4.2;
        read.summary = darcbench_protocol::stats::summarize(&[4.2; 5]).unwrap();
        b.scores = darcbench_scoring::ScoringModel::current().score_run(b.run.profile, &b.modules);
        let kept = 100.0 * b.scores.sustained.as_ref().unwrap().retention;
        assert!(kept < 100.0);
        b.telemetry.samples = 3600;
        for (i, w) in b.telemetry.cycle_windows.iter_mut().enumerate() {
            w.start = i * 900;
            w.end = w.start + 900;
        }
        b.sustained_diagnosis = Some(crate::diagnosis::SustainedDiagnosis {
            cause: crate::diagnosis::SustainedCause::BurstCreditExhaustion,
            explanation: "Steal rose while the clock held steady.".into(),
            evidence: crate::diagnosis::SustainedEvidence {
                steal_pct_opening: 0.2,
                steal_pct_closing: 61.0,
                steal_pct_stddev: 28.0,
                frequency_drop: Some(0.0),
                temperature_rise_c: None,
                samples: 3600,
                ..Default::default()
            },
        });
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let html = render(&b);

        assert!(
            html.contains("Sustained Performance Score"),
            "{:?}",
            crate::verify_offline(&b).evidence
        );
        assert!(
            html.contains("Burst credits exhausted"),
            "the cause must be named"
        );
        assert!(html.contains("Steal rose while the clock held steady."));
        assert!(html.contains(&format!("{kept:.1}% of the opening window")));
        // The evidence, so the diagnosis can be argued with rather than trusted.
        assert!(html.contains("61.0%"));
        assert!(html.contains("Insufficient temperature observations"));
        // And which subsystem lost the most.
        assert!(html.contains("storage.mixed/sequential_read.qd1</code> 42%"));

        // A single-pass run shows none of it rather than an empty section.
        let plain = render(&bundle());
        assert!(!plain.contains("Sustained performance"));
        assert!(!plain.contains("Sustained Performance Score"));
    }

    /// A watchdog abort and an operator cancelling look identical without this.
    #[test]
    fn a_run_stopped_by_the_watchdog_says_so_on_the_page() {
        let mut b = bundle();
        b.run.stopped_because =
            Some("Stopped by the watchdog: package temperature held at 101 C.".into());
        let html = render(&b);
        assert!(html.contains("stopped early"));
        assert!(html.contains("101 C"));
        assert!(!render(&bundle()).contains("stopped early"));
    }

    #[test]
    fn report_includes_provenance_and_signature_state() {
        let html = render(&bundle());
        assert!(html.contains("Provenance"));
        assert!(html.contains("unsigned"));
        assert!(html.contains("darcbench.bundle/1"));
    }

    #[test]
    fn signed_bundle_shows_the_key_id() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let mut b = bundle();
        let digest = format!("sha256:{}", "a".repeat(64));
        b.meta.agent_build_hash = Some(digest.clone());
        assert!(!render(&b).contains(&digest));
        b.sign(&key).expect("sign");
        let html = render(&b);
        assert!(html.contains(&key.key_id()));
        assert!(!html.contains("unsigned"));
        assert!(html.contains(&digest));
        let changed = format!("sha256:{}", "b".repeat(64));
        b.meta.agent_build_hash = Some(changed.clone());
        assert!(!render(&b).contains(&changed));
    }
}
