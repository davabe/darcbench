//! A terminal view of a checked local recording. The signed inputs may
//! come from another machine. Never echo inventory, arbitrary free text or
//! terminal control sequences, even from a correctly signed bundle.

use crate::{artifacts, cli::noteln};
use anyhow::{Context, Result};
use darcbench_protocol::ResultState;
use darcbench_report::{
    event_log::VerifiedSummary, performance_diagnostics, score_notes, AuthenticatedBundle, Bundle,
    EvidenceCounts, PerformanceDiagnostics,
};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

pub(crate) mod score;
mod timeline;

#[derive(Clone, Copy)]
pub(crate) enum View<'a> {
    Summary,
    Sheet,
    Score {
        json: bool,
    },
    Timeline {
        json: bool,
        external_above: Option<darcbench_report::event_log::ExternalThreshold>,
    },
    Samples {
        selection: &'a crate::samples::Selection,
        cycle: u32,
        json: bool,
    },
}

impl View<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Summary => "Summary",
            Self::Sheet => "Score sheet",
            Self::Score { .. } => "Score breakdown",
            Self::Timeline { .. } => "Timeline",
            Self::Samples { .. } => "Samples",
        }
    }
}

pub(crate) fn report(state_dir: &Path, run_id: Option<String>, view: View<'_>) -> Result<i32> {
    let _state = artifacts::state_lock(state_dir, false)?;
    let read = artifacts::archive_lock(state_dir)?;
    let runs = state_dir.join("runs");
    let bundle = match run_id {
        Some(raw) => {
            let bundle = artifacts::read_bundle(&runs, &raw.parse()?)?;
            let Ok(checked) = AuthenticatedBundle::try_from(bundle) else {
                noteln!(
                    "{} unavailable. {}",
                    view.name(),
                    darcbench_report::event_log::LogError::Signature
                );
                return Ok(3);
            };
            checked
        }
        None => super::latest_bundle(&runs)?,
    };
    let events = artifacts::open_file(&runs, &bundle.run.run_id, "events.ndjson")
        .with_context(|| format!("{} needs the run's own readable events.ndjson", view.name()))?;
    let mut text = Vec::new();
    let code = review(&bundle, BufReader::new(events), &mut text, view)?;
    // A pipe to a slow reader must never keep a measurement from starting.
    drop(read);
    if !text.is_empty() {
        let mut stdout = io::stdout().lock();
        stdout.write_all(&text)?;
        stdout.flush()?;
    }
    Ok(code)
}

fn review(
    b: &AuthenticatedBundle,
    events: impl BufRead,
    out: &mut impl Write,
    view: View<'_>,
) -> io::Result<i32> {
    let label = view.name();
    let (check, log) = match view {
        View::Score { .. } | View::Sheet => {
            return match score::read(b, events, None) {
                Ok(data) => {
                    if let View::Score { json } = view {
                        data.print(out, json)?;
                    } else {
                        out.write_all(data.sheet().as_bytes())?;
                    }
                    Ok(0)
                }
                Err(error) => {
                    noteln!("{label} unavailable. {}", error.message());
                    Ok(3)
                }
            };
        }
        View::Samples {
            selection,
            cycle,
            json,
        } => {
            return match crate::samples::read(b, events, selection, cycle, None) {
                Ok(data) => data.print(out, json),
                Err(error) => {
                    noteln!("Samples unavailable. {}", error.message());
                    Ok(3)
                }
            };
        }
        View::Summary => {
            let (check, log) = b.verify_recording(events);
            (check, log.map(|summary| (summary, None)))
        }
        View::Timeline { external_above, .. } => (
            b.verify_offline(),
            b.recording_timeline_with_external_cpu(events, external_above),
        ),
    };
    let (verified, series) = match log {
        Ok(valid) => valid,
        Err(reason) => {
            noteln!("{label} unavailable. {reason}");
            return Ok(3);
        }
    };
    let Ok(counts) = check.evidence else {
        noteln!("{label} unavailable. Inconsistent measurement evidence.");
        return Ok(3);
    };
    if check.score_card != Some(Ok(())) || check.recomputation_matched != Some(true) {
        noteln!("{label} unavailable. The score card could not be reproduced.");
        return Ok(3);
    }
    let verdict = check.verdict.state;
    let invalid = verdict == ResultState::Invalid || !b.source_allows_scores();
    if matches!(view, View::Timeline { json: true, .. }) {
        crate::write_json_line(
            out,
            &serde_json::json!({
                "schema": "darcbench.timeline/1",
                "run_id": b.run.run_id,
                "state": b.run.state,
                "profile": b.run.profile,
                "local_verdict": verdict,
                "bundle_digest": verified.bundle_digest,
                "events": verified.events,
                "conditions": b.run.conditions(),
                "telemetry_recomputed": verified.telemetry_recomputed,
                "timeline": series,
            }),
            false,
        )?;
        return Ok(if invalid { 3 } else { 0 });
    }
    heading(out, b, verdict, counts, &verified)?;
    if matches!(view, View::Timeline { .. }) {
        if invalid {
            writeln!(
                out,
                "Interrupted or invalid run. Readings are for diagnosis only."
            )?;
        }
        timeline::print(out, series.as_ref())?;
        return Ok(if invalid { 3 } else { 0 });
    }
    interrupted(out, &darcbench_report::interrupted_attempts(b))?;
    interrupted_streams(out, &verified.interrupted_streams)?;
    if invalid {
        writeln!(out, "Scores withheld. Keep the recording for diagnosis.")?;
        return Ok(3);
    }
    let card = &b.scores;
    let label = if card.uncalibrated {
        "uncalibrated"
    } else {
        "local"
    };
    writeln!(out, "Scores ({label})   {}", score_notes::coverage(card))?;
    if let Some(total) = card.total {
        let cap = if card.weak_link_applied {
            "   weak-link cap applied"
        } else {
            ""
        };
        writeln!(out, "Total          {total:.1}{cap}")?;
    } else {
        writeln!(out, "Total          unavailable")?;
    }
    writeln!(out, "Stability      {}", score_notes::stability(card))?;
    for group in card.categories.chunks(3) {
        write!(out, "Categories   ")?;
        for c in group {
            write!(out, "  {} {:.0}", c.key.key(), c.score)?;
        }
        writeln!(out)?;
    }
    let details = performance_diagnostics(b);
    observations(out, &details)?;
    if let Some(plan) = darcbench_report::MemoryPlan::common(&b.modules) {
        memory_plan(out, &plan)?;
    }
    if verified.telemetry_recomputed {
        telemetry(out, &b.telemetry)?;
    }
    writeln!(out, "Details        report {} --diagnostics", b.run.run_id)?;
    Ok(0)
}

fn memory_plan(out: &mut impl Write, plan: &darcbench_report::MemoryPlan) -> io::Result<()> {
    use darcbench_report::measurement::{bytes, cache_probe};
    writeln!(
        out,
        "Memory stream  {} single, {} x {} = {} multi",
        bytes(plan.single_bytes),
        plan.threads,
        bytes(plan.multi_bytes_per_thread),
        bytes(plan.multi_bytes_aggregate)
    )?;
    let share = plan
        .cache_review
        .as_ref()
        .map(|r| r.shared_l2_bytes_per_worker);
    writeln!(
        out,
        "Cache probe    {}",
        cache_probe(plan.cache_bytes, share)
    )?;
    writeln!(
        out,
        "Cache scope    Actual placement and cache residency are unknown."
    )
}

fn interrupted_streams(
    out: &mut impl Write,
    rows: &[darcbench_report::event_log::InterruptedStream],
) -> io::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    const LIMIT: usize = 8;
    writeln!(
        out,
        "Interrupted samples   events only, excluded from scoring"
    )?;
    for row in rows.iter().take(LIMIT) {
        writeln!(
            out,
            "  {} cycle {} ({:?})   {} warmup, {} measured, {} zero",
            row.module,
            row.cycle,
            row.status,
            row.warmup_events,
            row.measured_events,
            row.zero_values
        )?;
        let phase = if row.last_warmup {
            "warmup"
        } else {
            "measured"
        };
        writeln!(
            out,
            "    Last sample #{}   {} rep {} ({phase})",
            row.last_seq, row.last_metric, row.last_rep
        )?;
    }
    if rows.len() > LIMIT {
        writeln!(
            out,
            "  {} more streams in verify --events with --json",
            rows.len() - LIMIT
        )?;
    }
    Ok(())
}

fn interrupted(
    out: &mut impl Write,
    rows: &[darcbench_report::InterruptedAttempt],
) -> io::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    const LIMIT: usize = 8;
    writeln!(
        out,
        "Interrupted attempts   retained observations only, excluded from scoring"
    )?;
    for row in rows.iter().take(LIMIT) {
        writeln!(out, "Cycle {}   {:?}", row.cycle, row.status)?;
        for line in row.lines() {
            writeln!(out, "  {line}")?;
        }
    }
    if rows.len() > LIMIT {
        writeln!(
            out,
            "  {} more attempts in --diagnostics",
            rows.len() - LIMIT
        )?;
    }
    Ok(())
}

fn heading(
    out: &mut impl Write,
    b: &Bundle,
    verdict: ResultState,
    c: EvidenceCounts,
    log: &VerifiedSummary,
) -> io::Result<()> {
    let r = &b.run;
    writeln!(
        out,
        "DARCBench      {}   {:?}   {:.1} s",
        r.run_id,
        r.state,
        r.duration_ms as f64 / 1000.
    )?;
    let workload = r
        .workload_profile
        .map(|p| p.as_str())
        .unwrap_or("unrecorded");
    writeln!(
        out,
        "Local verdict  {verdict:?}   profile {}   workload {workload}",
        r.profile.as_str()
    )?;
    let hash = b
        .meta
        .reported_executable_hash()
        .and_then(|h| h.strip_prefix("sha256:"));
    writeln!(out, "Agent SHA256   {}", hash.unwrap_or("unavailable"))?;
    writeln!(
        out,
        "Checks         signature OK   score card OK   {} events checked",
        log.events
    )?;
    writeln!(
        out,
        "Evidence       {} sampled metrics   {} summary only",
        c.sampled_metrics, c.summary_only_metrics
    )?;
    if !c.all_contracts_checked() {
        writeln!(
            out,
            "Attempts       {} unknown contracts   {} incomplete   {} skipped",
            c.unknown_contract_modules, c.incomplete_modules, c.unattempted_modules
        )?;
    }
    let degraded = b
        .modules
        .iter()
        .filter(|m| m.status == darcbench_protocol::metrics::ModuleStatus::Degraded)
        .count();
    if degraded > 0 {
        writeln!(
            out,
            "Degraded       {degraded} module attempts. Review the reported warnings."
        )?;
    }
    if c.changed_comparability_modules > 0 {
        writeln!(
            out,
            "Settings       {} modules changed between cycles",
            c.changed_comparability_modules
        )?;
    }
    if !c.comparison_facts_checked() || hash.is_none() {
        writeln!(
            out,
            "Comparison     gaps in the evidence. Check before comparing runs."
        )?;
    }
    let conditions = r.conditions();
    if let Some(target) = conditions.target_summary() {
        writeln!(out, "Time target    {target}")?;
    }
    if conditions.guard_messages > 0 {
        writeln!(
            out,
            "Guards         incomplete or unavailable checks ({})",
            conditions.guard_messages
        )?;
        for guard in &conditions.guard_limits {
            writeln!(out, "               {}", guard.summary())?;
        }
    }
    if let Some(stop) = conditions.stop_notice {
        let reason = match stop {
            darcbench_report::StopNotice::WriteAllowance => {
                "next storage cycle would exceed the write budget"
            }
            darcbench_report::StopNotice::Other => {
                "see the saved HTML report for the recorded reason"
            }
        };
        writeln!(out, "Early stop     {reason}")?;
    }
    if !log.telemetry_recomputed {
        writeln!(
            out,
            "Telemetry      historical coverage. Reconstruction unavailable."
        )?;
    }
    Ok(())
}

fn variation(out: &mut impl Write, v: &darcbench_scoring::Variation) -> io::Result<()> {
    let pct = score_notes::cv;
    writeln!(
        out,
        "Series CV      Cycle {} median (CVs/present)   Peak across all cycles",
        v.scored_cycle
    )?;
    for row in &v.categories {
        let name = row.category.key();
        let median = row.median_cv.map_or_else(|| "n/a".into(), pct);
        let coverage = format!("({}/{})", row.with_cv, row.present);
        let first = format!("{name:<15}{median:>8} {coverage:<9}");
        let Some(peak) = &row.peak else {
            writeln!(out, "{}   unavailable", first.trim_end())?;
            continue;
        };
        let value = pct(peak.cv);
        let line = format!("{first} {value:>8} c{}", peak.cycle);
        let key = safe_key(&peak.key);
        if line.len() + key.len() < 80 {
            writeln!(out, "{line} {key}")?;
        } else {
            writeln!(out, "{line}\n               {key}")?;
        }
    }
    if v.categories.iter().any(|row| !row.included_in_stability) {
        writeln!(out, "               Network is excluded from stability.")?;
    }
    Ok(())
}

fn pgbench(out: &mut impl Write, d: &PerformanceDiagnostics) -> io::Result<()> {
    use darcbench_report::measurement::{milliseconds, time_share};
    let mut rows = d
        .cycles
        .iter()
        .flat_map(|c| c.pgbench_timing.iter().map(move |t| (c.cycle, t)))
        .peekable();
    let Some((_, first)) = rows.peek() else {
        return Ok(());
    };
    writeln!(
        out,
        "PostgreSQL     Scheduled time includes dispatch lag. All times in ms."
    )?;
    writeln!(
        out,
        "               After dispatch includes client and database work."
    )?;
    writeln!(
        out,
        "               {} clients at {} tx/s allow {} ms on average after dispatch.",
        first.clients,
        first.offered_tps,
        first.client_budget_ms()
    )?;
    for (cycle, t) in rows.by_ref().take(6) {
        writeln!(
            out,
            "  c{cycle} {}   {} transactions at {} offered tx/s",
            t.phase, t.transactions, t.offered_tps
        )?;
        writeln!(
            out,
            "    Mean       scheduled {:>10}   lag {:>10}   after {:>10}",
            milliseconds(t.mean_scheduled_ms()),
            milliseconds(t.mean_lag_ms()),
            milliseconds(t.mean_after_dispatch_ms())
        )?;
        if let Some(p) = &t.p95 {
            writeln!(
                out,
                "    p95        scheduled {:>10.3}   lag {:>10.3}   after {:>10.3}",
                p.scheduled_us as f64 / 1000.,
                p.lag_us as f64 / 1000.,
                p.after_dispatch_us as f64 / 1000.
            )?;
        } else {
            writeln!(out, "    p95        unavailable below 20 transactions")?;
        }
        let state = if t.generator_saturated {
            "generator saturated"
        } else {
            "within tolerance"
        };
        writeln!(
            out,
            "    Lag share  {}   {state} (reported mean limit {} ms)",
            time_share(t.lag_share()),
            t.tolerance_ms
        )?;
    }
    if rows.next().is_some() {
        writeln!(
            out,
            "               First 6 phases shown. See --diagnostics for all phases."
        )?;
    }
    writeln!(
        out,
        "               Each p95 ranks its own observations. Percentiles do not add."
    )
}

fn cycle_dips(out: &mut impl Write, d: &darcbench_report::CycleDips) -> io::Result<()> {
    const LIMIT: usize = 3;
    let affected = d.affected();
    writeln!(
        out,
        "Cycle dips     {}/{} series below {:.0}% of their opening median at least once",
        affected.len(),
        d.rows.len(),
        d.threshold * 100.
    )?;
    writeln!(
        out,
        "               {} opening cycles, {} later. Gaps end a streak.",
        d.opening_cycles, d.later_cycles
    )?;
    for row in affected.iter().take(LIMIT) {
        let Some(range) = row.longest else { continue };
        let key = safe_key(&row.key);
        let note = if row.includes_degraded {
            " (includes degraded cycles)"
        } else {
            ""
        };
        let span = if range.first == range.last {
            format!("c{}", range.first)
        } else {
            format!("c{}-c{}", range.first, range.last)
        };
        writeln!(out, "  {key}{note}")?;
        writeln!(
            out,
            "    {}/{} below, low {} at c{}, longest {span}",
            row.below,
            row.checked,
            row.low_percent(),
            row.worst_cycle
        )?;
        writeln!(
            out,
            "    Cycles with a low rep {}, with all reps low {}",
            row.any_rep_below, row.all_reps_below
        )?;
    }
    if affected.len() > LIMIT {
        writeln!(
            out,
            "               {} more in --diagnostics",
            affected.len() - LIMIT
        )?;
    }
    Ok(())
}

fn observations(out: &mut impl Write, d: &PerformanceDiagnostics) -> io::Result<()> {
    if let Some(v) = &d.variation {
        variation(out, v)?;
    }
    if d.across_cycles {
        let complete = d.cycles.iter().filter(|c| c.complete_for_retention).count();
        writeln!(
            out,
            "Cycles         {} observed   {complete} complete for retention",
            d.observed_cycles
        )?;
        if let Some(retained) = d.aggregate_retention {
            writeln!(
                out,
                "Retention      {:.2}%   closing vs opening windows",
                retained * 100.
            )?;
            if let Some((value, key)) = d
                .metrics
                .iter()
                .filter(|m| m.consistent_series)
                .filter_map(|m| Some((m.retention?, m.key.as_str())))
                .min_by(|a, b| a.0.total_cmp(&b.0))
            {
                writeln!(
                    out,
                    "Lowest         {:.2}%   {}",
                    value * 100.,
                    safe_key(key)
                )?;
            }
        } else {
            writeln!(out, "Retention      unavailable")?;
        }
        if let Some(dips) = &d.cycle_dips {
            cycle_dips(out, dips)?;
        }
    } else if let Some(cap) = d.cycles.first().and_then(|c| c.web_capacity.as_ref()) {
        writeln!(
            out,
            "Web CPU        process time per response, client and server combined"
        )?;
        for shape in &cap.shapes {
            let us = shape
                .cpu_us_per_success
                .map_or_else(|| "unavailable".into(), |n| format!("{n:.2} us"));
            writeln!(out, "               {:<26} {us}", shape.key)?;
        }
    }
    pgbench(out, d)?;
    if let Some(cpu) = &d.cpu_scaling {
        let mut ranked = cpu.kernels.iter().collect::<Vec<_>>();
        ranked.sort_by(|a, b| a.speedup.total_cmp(&b.speedup));
        if let (Some(lo), Some(hi)) = (ranked.first(), ranked.last()) {
            writeln!(
                out,
                "CPU speedup    {} logical workers vs 1, median per kernel",
                cpu.workers
            )?;
            let [a, b, _] = darcbench_report::measurement::format_row([lo.speedup, hi.speedup, 1.]);
            let first = format!("{a}x {}", lo.key);
            let last = format!("{b}x {}", hi.key);
            if a == b {
                writeln!(out, "               {a}x across all kernels")?;
            } else if first.len() + last.len() <= 60 {
                writeln!(out, "               {first} to {last}")?;
            } else {
                writeln!(out, "Lowest speedup {first}")?;
                writeln!(out, "Highest        {last}")?;
            }
            if let Some(t) = cpu.affinity_topology {
                let shape = if t.includes_siblings {
                    "siblings allowed"
                } else {
                    "one per core"
                };
                writeln!(
                    out,
                    "Affinity       {} logical CPUs, {} cores, {shape}",
                    t.allowed_cpus, t.reported_cores
                )?;
            }
            if cpu.degraded_cycles > 0 {
                writeln!(
                    out,
                    "CPU caution    {} of {} cycles degraded",
                    cpu.degraded_cycles, cpu.cycles
                )?;
            }
        }
    }
    let mut screened = 0;
    let mut signals = 0;
    let mut inside = 0;
    let mut checked = 0;
    for metric in &d.metrics {
        if let Some(spread) = metric.spread.as_ref().filter(|s| s.middle_ratio.is_some()) {
            screened += 1;
            signals += usize::from(spread.needs_review());
        }
        inside += metric.within_cycle_signals;
        checked += metric.within_cycles_checked;
    }
    let sample = if d.across_cycles {
        "cycle series"
    } else {
        "repetition series"
    };
    if screened == 0 {
        writeln!(out, "Spread         no eligible {sample} to screen")?;
    } else {
        writeln!(
            out,
            "Spread         {signals}/{screened} {sample} flagged for review"
        )?;
    }
    if d.across_cycles && checked > 0 {
        writeln!(
            out,
            "Within cycles  {inside}/{checked} repetition series flagged for review"
        )?;
    }
    Ok(())
}

fn safe_key(s: &str) -> &str {
    if (1..=48).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"./_-".contains(&c))
    {
        s
    } else {
        "metric name omitted"
    }
}

fn telemetry(out: &mut impl Write, t: &darcbench_report::TelemetrySummary) -> io::Result<()> {
    let n = t.samples;
    let samples = |v: Option<usize>| v.map_or_else(|| "?".into(), |k| k.to_string());
    writeln!(
        out,
        "Telemetry      {n} ticks   CPU {}/{}   external CPU {}/{}",
        samples(t.cpu_samples),
        n,
        samples(t.cpu_external_samples),
        n
    )?;
    let temp = |v: Option<f64>| v.map_or_else(|| "n/a".into(), |x| format!("{x:.1} C"));
    let partial = if t.cpu_critical_margin_c_min.is_some()
        && (t.cpu_critical_margin_partial || t.cpu_critical_margin_samples != Some(n))
    {
        " (partial)"
    } else {
        ""
    };
    writeln!(
        out,
        "CPU thermal    peak {}   min critical margin {}{partial}",
        temp(t.cpu_temp_c_max),
        temp(t.cpu_critical_margin_c_min)
    )?;
    if t.cpu_external_samples.is_some_and(|k| k > 0) {
        writeln!(
            out,
            "External CPU   {:.2}% peak across the measured intervals",
            t.cpu_external_busy_pct_max
        )?;
    }
    if let Some(rss) = t.agent_rss {
        writeln!(
            out,
            "Agent RSS      {:.2} MiB sampled peak   {}/{n} ticks",
            rss.max_bytes as f64 / 1048576.,
            rss.samples
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    pub(super) fn historical() -> Bundle {
        serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap()
    }

    #[test]
    fn memory_summary_preserves_exact_cache_boundaries_and_unknowns() {
        let mut plan = darcbench_report::MemoryPlan {
            threads: 8,
            single_bytes: 32 << 20,
            multi_bytes_per_thread: 4 << 20,
            multi_bytes_aggregate: 32 << 20,
            cache_bytes: 512 << 10,
            domain_check_supported: true,
            cache_review: None,
        };
        let view = |plan: &darcbench_report::MemoryPlan| {
            let mut out = Vec::new();
            memory_plan(&mut out, plan).unwrap();
            let s = String::from_utf8(out).unwrap();
            assert!(s.is_ascii() && s.lines().all(|line| line.len() <= 80));
            assert!(s.contains("32 MiB single, 8 x 4 MiB = 32 MiB multi"));
            s
        };
        assert!(view(&plan).contains("512 KiB/worker, L2 share unknown"));
        for (share, expected) in [
            (524287, "above modeled L2 share (524287 B)"),
            (524288, "equals modeled L2 share (512 KiB)"),
            (524289, "below modeled L2 share (524289 B)"),
        ] {
            plan.cache_review = Some(darcbench_report::CacheReview {
                last_level_domains: 1,
                largest_llc_bytes: 8 << 20,
                concurrent_llc_bytes: 8 << 20,
                largest_l2_bytes: 2 * share,
                shared_l2_bytes_per_worker: share,
                single_small: false,
                multi_small: false,
                cache_may_spill: plan.cache_bytes > share,
            });
            assert!(view(&plan).contains(expected));
        }
    }

    #[test]
    fn dips_limit_the_terminal_list_and_withhold_untrusted_labels() {
        let data = darcbench_report::CycleDips {
            opening_cycles: 3,
            later_cycles: 6,
            threshold: 0.95,
            rows: (0..4)
                .map(|i| darcbench_report::DipSeries {
                    key: if i == 0 {
                        "memory.bandwidth/cache_read.multi".into()
                    } else {
                        "\x1b[2Jhidden".into()
                    },
                    opening_median: 100.,
                    checked: 6,
                    below: 2,
                    any_rep_below: 4,
                    all_reps_below: 1,
                    longest: Some(darcbench_report::CycleRange { first: 4, last: 5 }),
                    worst_cycle: 5,
                    worst_ratio: 0.942,
                    includes_degraded: i == 0,
                })
                .collect(),
        };
        let mut out = Vec::new();
        cycle_dips(&mut out, &data).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.lines().all(|s| s.len() <= 80 && s.is_ascii()));
        assert!(!text.contains("hidden"));
        assert!(text.contains("4/4 series below 95%"));
        assert!(text.contains("Cycles with a low rep 4, with all reps low 1"));
        assert!(text.contains("includes degraded cycles"));
        assert!(text.contains("1 more in --diagnostics"));
        assert_eq!(
            text.matches("2/6 below, low 94.20% at c5, longest c4-c5")
                .count(),
            3
        );
    }

    #[test]
    fn partial_samples_stay_identifiable_and_outside_estimates() {
        let rows: Vec<_> = (0..10)
            .map(|cycle| darcbench_report::event_log::InterruptedStream {
                module: "memory.bandwidth".parse().unwrap(),
                cycle,
                status: darcbench_protocol::metrics::ModuleStatus::Failed,
                warmup_events: 4,
                measured_events: 20,
                zero_values: 0,
                last_seq: 37 + 100 * u64::from(cycle),
                last_metric: "sequential_write.multi".into(),
                last_rep: 5,
                last_warmup: false,
            })
            .collect();
        let mut out = Vec::new();
        interrupted_streams(&mut out, &[]).unwrap();
        assert!(out.is_empty());
        interrupted_streams(&mut out, &rows).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("excluded from scoring"));
        assert!(text.contains("4 warmup, 20 measured, 0 zero"));
        assert!(text.contains("#37   sequential_write.multi rep 5 (measured)"));
        assert_eq!(text.matches("Last sample").count(), 8);
        assert!(text.contains("2 more streams in verify"));
    }

    #[test]
    fn limit_the_terminal_prefix_and_point_to_complete_diagnostics() {
        let row = darcbench_report::InterruptedAttempt {
            cycle: 3,
            status: darcbench_protocol::metrics::ModuleStatus::Cancelled,
            detail: darcbench_report::InterruptedDetail::Network {
                bytes_spent: 1024,
                ceiling_bytes: 536870912,
                refused_status: Some(429),
            },
        };
        let mut rendered = Vec::new();
        interrupted(&mut rendered, &[]).unwrap();
        assert!(rendered.is_empty());
        interrupted(&mut rendered, &vec![row; 10]).unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(text.contains("excluded from scoring"));
        assert!(text.contains("Cycle 3   Cancelled"));
        assert!(text.contains("1024 of 536870912"));
        assert_eq!(text.matches("Rejected HTTP response 429").count(), 8);
        assert!(text.contains("2 more attempts in --diagnostics"));
    }

    #[test]
    fn series_variation_names_the_exact_peak_cycle_with_safe_metric_keys() {
        let mut data = performance_diagnostics(&historical()).variation.unwrap();
        let row = &mut data.categories[0];
        row.category = darcbench_scoring::CategoryKey::Network;
        row.median_cv = Some(0.00001);
        row.included_in_stability = false;
        row.peak = Some(darcbench_scoring::PeakVariation {
            cycle: 99,
            key: "cpu.mixed/experimental\x1b[2J".into(),
            cv: 0.375,
            degraded: true,
            summary_only: false,
        });
        let mut out = vec![];
        variation(&mut out, &data).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("37.50% c99 metric name omitted"));
        assert!(text.contains("<0.01%"));
        assert!(!text.contains("experimental"));
        assert!(text.contains("Network is excluded"));
        assert!(text.lines().all(|line| line.len() <= 80));
    }

    #[test]
    fn no_numbers_before_signature_evidence_and_log_verification() {
        let mut bundle = historical();
        let mut out = vec![];
        let checked = AuthenticatedBundle::try_from(bundle.clone()).unwrap();
        let selection = "cpu.mixed/integer_sort.multi".parse().unwrap();
        for view in [
            View::Summary,
            View::Sheet,
            View::Score { json: false },
            View::Score { json: true },
            View::Timeline {
                json: false,
                external_above: None,
            },
            View::Timeline {
                json: true,
                external_above: None,
            },
            View::Timeline {
                json: true,
                external_above: Some("0.5".parse().unwrap()),
            },
            View::Samples {
                selection: &selection,
                cycle: 0,
                json: true,
            },
            View::Samples {
                selection: &selection,
                cycle: 0,
                json: false,
            },
        ] {
            assert_eq!(review(&checked, &b""[..], &mut out, view).unwrap(), 3);
            assert!(out.is_empty());
        }
        bundle.signature = None;
        assert!(AuthenticatedBundle::try_from(bundle).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn omit_terminal_controls_and_unbounded_or_noncanonical_fields() {
        let bad = "untrusted\x1b[0m\n";
        let mut b = historical();
        b.run.guards_not_enforced = vec![bad.into()];
        b.run.stopped_because = Some(bad.into());
        b.run.cycle_target_minutes = Some(3);
        b.run.duration_ms = 168_447;
        b.meta.agent_build_hash = Some(bad.into());
        let log = VerifiedSummary {
            events: 99,
            telemetry_recomputed: false,
            bundle_digest: bad.into(),
            agent_rss_by_cycle: vec![],
            interrupted_streams: vec![],
        };
        let mut out = vec![];
        heading(
            &mut out,
            &b,
            ResultState::Invalid,
            EvidenceCounts::default(),
            &log,
        )
        .unwrap();
        let s = String::from_utf8(out).unwrap();
        for x in ["untrusted", "\x1b"] {
            assert!(!s.contains(x));
        }
        for x in [
            "Invalid",
            "unavailable",
            "Other guard limitation",
            "3 min requested, 11.553 s below target",
            "99 events",
            "Reconstruction unavailable",
        ] {
            assert!(s.contains(x));
        }
        for key in [bad, "", "a b", "ab\r", "\u{202e}spoof", &"x".repeat(49)] {
            assert_eq!(safe_key(key), "metric name omitted");
        }
        assert_eq!(
            safe_key("cpu.mixed/json_roundtrip.single"),
            "cpu.mixed/json_roundtrip.single"
        );
    }

    #[test]
    fn missing_intervals_do_not_become_zero_external_load_or_full_thermal_coverage() {
        let mut t = historical().telemetry;
        t.samples = 5;
        t.cpu_samples = None;
        t.cpu_external_samples = Some(0);
        t.cpu_temp_c_max = None;
        t.cpu_critical_margin_c_min = None;
        t.cpu_critical_margin_samples = Some(0);
        t.agent_rss = None;
        let mut out = vec![];
        telemetry(&mut out, &t).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("CPU ?/5   external CPU 0/5") && text.contains("peak n/a"));
        for x in ["External CPU", "Agent RSS", "(partial)"] {
            assert!(!text.contains(x));
        }
        t.cpu_external_samples = Some(3);
        t.cpu_external_busy_pct_max = 1.25;
        t.cpu_critical_margin_c_min = Some(21.);
        for (samples, sensor_partial, partial) in [
            (None, false, true),
            (Some(1), false, true),
            (Some(5), true, true),
            (Some(5), false, false),
        ] {
            t.cpu_critical_margin_samples = samples;
            t.cpu_critical_margin_partial = sensor_partial;
            let mut out = vec![];
            telemetry(&mut out, &t).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("1.25% peak") && text.contains("21.0 C"));
            assert_eq!(text.contains("(partial)"), partial);
        }
    }

    #[test]
    fn pgbench_summary_bounds_lines_and_preserves_tiny_positive_intervals() {
        use darcbench_report::{PgbenchP95, PgbenchTiming};
        let mut d = performance_diagnostics(&historical());
        let mut out = vec![];
        pgbench(&mut out, &d).unwrap();
        assert!(out.is_empty());
        let mut row = PgbenchTiming {
            phase: "write",
            clients: 4,
            offered_tps: 200,
            transactions: 8192,
            scheduled_us: 8192 * 300_000_000,
            lag_us: 8192 * 300_000_000 - 1,
            after_dispatch_us: 1,
            reported_lag_ms: 300000.,
            tolerance_ms: 5.,
            generator_saturated: true,
            p95: Some(PgbenchP95 {
                scheduled_us: 300000000,
                lag_us: 300000000,
                after_dispatch_us: 0,
            }),
        };
        d.cycles.truncate(1);
        d.cycles[0].cycle = u32::MAX;
        d.cycles[0].pgbench_timing = vec![row.clone(); 7];
        row.phase = "read";
        row.transactions = 19;
        row.p95 = None;
        row.scheduled_us = 19000;
        row.lag_us = 1;
        row.after_dispatch_us = 18999;
        row.reported_lag_ms = 0.;
        row.generator_saturated = false;
        d.cycles[0].pgbench_timing[0] = row;
        pgbench(&mut out, &d).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("Lag share").count(), 6);
        assert!(text.contains("First 6 phases") && text.contains("--diagnostics"));
        assert!(text.contains("unavailable below 20") && text.contains("within tolerance"));
        assert!(text.contains(">99.99%") && text.contains("<0.01%") && text.contains("<0.001"));
        assert!(text.contains("generator saturated") && text.lines().all(|l| l.len() <= 80));
    }

    #[test]
    fn cpu_summary_separates_allowed_threads_from_workers_and_quality() {
        use darcbench_inventory::cpu::AffinityTopology;
        use darcbench_report::{CpuScaling, KernelScaling};
        let mut d = performance_diagnostics(&historical());
        for (cores, label) in [
            (None, ""),
            (Some(4), "siblings allowed"),
            (Some(8), "one per core"),
        ] {
            d.cpu_scaling = Some(CpuScaling {
                workers: 4,
                cycles: 3,
                degraded_cycles: 1,
                affinity_topology: cores.map(|n| AffinityTopology {
                    allowed_cpus: 8,
                    reported_cores: n,
                    includes_siblings: n < 8,
                }),
                kernels: vec![KernelScaling {
                    key: "integer_sort",
                    speedup: 2.,
                    efficiency: 0.5,
                    min_speedup: 1.5,
                    max_speedup: 2.5,
                    speedup_after_one_replacement: [1.7, 2.3],
                }],
            });
            let mut out = vec![];
            observations(&mut out, &d).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("4 logical workers vs 1"));
            assert!(text.contains("1 of 3 cycles degraded"));
            if let Some(n) = cores {
                assert!(text.contains(&format!("8 logical CPUs, {n} cores, {label}")));
            } else {
                assert!(!text.contains("Affinity"));
            }
        }
    }

    #[test]
    fn short_series_do_not_count_as_a_negative_spread_screen() {
        let mut d = performance_diagnostics(&historical());
        assert!(!d.metrics.is_empty());
        d.metrics.truncate(1);
        let mut series = darcbench_report::SeriesSpread {
            full_ratio: 2.,
            middle_ratio: None,
            adjacent_ratio: Some(1.5),
            separation: None,
        };
        for (middle, needle) in [(None, "no eligible"), (Some(1.), "0/1"), (Some(2.), "1/1")] {
            series.middle_ratio = middle;
            d.metrics[0].spread = Some(series.clone());
            let mut out = vec![];
            observations(&mut out, &d).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(
                text.lines()
                    .any(|l| l.starts_with("Spread") && l.contains(needle)),
                "{text}"
            );
        }
    }
}
