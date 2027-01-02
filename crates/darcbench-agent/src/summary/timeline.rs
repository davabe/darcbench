//! Compact terminal table. The JSON view retains unrounded ranges and counts.
use darcbench_report::event_log::{ObservedRange, TelemetryTimeline};
use std::io::{self, Write};

fn extreme(value: Option<ObservedRange>, ticks: usize, minimum: bool) -> String {
    let Some(range) = value else {
        return "-".into();
    };
    let n = if minimum { range.min } else { range.max };
    let suffix = if range.n < ticks { "*" } else { "" };
    if n == 0. {
        return format!("0{suffix}");
    }
    let v = if (0.01..100.).contains(&n.abs()) {
        format!("{n:.2}")
    } else if (100.0..10000.).contains(&n.abs()) {
        format!("{n:.1}")
    } else {
        format!("{n:.0e}")
    };
    format!("{v}{suffix}")
}

pub(super) fn print(out: &mut impl Write, timeline: Option<&TelemetryTimeline>) -> io::Result<()> {
    let Some(t) = timeline else {
        return writeln!(out, "No verifiable telemetry readings for this recording.");
    };
    writeln!(
        out,
        "Timeline       {} readings in {} windows of up to {} s",
        t.ticks,
        t.windows.len(),
        t.window_ms / 1000
    )?;
    if let Some(gap) = t.longest_gap {
        writeln!(
            out,
            "Longest gap    {:.3} s between readings at {:.3} s and {:.3} s",
            (gap.end_ms - gap.start_ms) as f64 / 1000.,
            gap.start_ms as f64 / 1000.,
            gap.end_ms as f64 / 1000.
        )?;
    }
    if let Some(r) = t.cycle_rss {
        let [opening, closing] =
            darcbench_report::measurement::format_row([r.opening_mib, r.closing_mib]);
        writeln!(out, "Agent RSS      Median of sampled minima per cycle")?;
        writeln!(out, "  First {} cycles   {opening} MiB", r.group_cycles)?;
        writeln!(out, "  Last  {} cycles   {closing} MiB", r.group_cycles)?;
        let counts = if r.min_ticks == r.max_ticks {
            r.min_ticks.to_string()
        } else {
            format!("{} to {}", r.min_ticks, r.max_ticks)
        };
        writeln!(
            out,
            "  {counts} readings per cycle. Child processes excluded."
        )?;
        writeln!(
            out,
            "  Retained results and allocator reuse can both raise the minimum."
        )?;
    }
    writeln!(
        out,
        "Window starts in seconds. CPU columns show peak percentages."
    )?;
    writeln!(
        out,
        "Minimum clock and critical margin. Peak temperature and agent RSS."
    )?;
    writeln!(
        out,
        "Residual CPU can include other work anywhere on the host."
    )?;
    writeln!(
        out,
        "A dash means no reading. * marks incomplete field or margin coverage."
    )?;
    writeln!(
        out,
        "Intervals use event times. Gaps can hide peaks between readings."
    )?;
    writeln!(
        out,
        "{:>7} {:>5} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "From s", "Ticks", "Busy", "Residual", "Steal", "MHz", "Temp C", "Gap C", "RSS MiB"
    )?;
    for (i, w) in t.windows.iter().enumerate() {
        let from = i as u64 * (t.window_ms / 1000);
        let mut margin = extreme(w.cpu_critical_margin_c, w.ticks, true);
        if w.partial_margin_ticks > 0 && margin != "-" && !margin.ends_with('*') {
            margin.push('*');
        }
        writeln!(
            out,
            "{from:>7} {:>5} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
            w.ticks,
            extreme(w.cpu_busy_pct, w.ticks, false),
            extreme(w.cpu_external_busy_pct, w.ticks, false),
            extreme(w.cpu_steal_pct, w.ticks, false),
            extreme(w.cpu_freq_mhz, w.ticks, true),
            extreme(w.cpu_temp_c, w.ticks, false),
            margin,
            extreme(w.agent_rss_mib, w.ticks, false)
        )?;
    }
    if let Some(activity) = &t.external_cpu {
        writeln!(
            out,
            "\nResidual CPU above {:?}% (before rounding)",
            activity.above_pct
        )?;
        if activity.available_ticks == 0 {
            return writeln!(out, "No residual CPU readings available.");
        }
        writeln!(
            out,
            "{} of {} available readings in {} groups.",
            activity.above_ticks, activity.available_ticks, activity.total_groups
        )?;
        if let Some(maximum) = &activity.unlisted_maximum {
            let g = &maximum.group;
            writeln!(
                out,
                "Highest reading {:?}% at {:.3} s in group {} (ticks {} to {}, cycle {}).",
                g.peak_pct,
                g.peak_ms as f64 / 1000.,
                maximum.group_number,
                g.first_tick,
                g.last_tick,
                g.peak_cycle.map_or_else(|| "-".into(), |n| n.to_string())
            )?;
        }
        if !activity.groups.is_empty() {
            writeln!(
                out,
                "Adjacent readings grouped by emission time in seconds. Cycles start at 0."
            )?;
            writeln!(
                out,
                "Activity between readings is unknown. A dash means no recorded cycle."
            )?;
            writeln!(
                out,
                "   First s     Last s   Count     Peak %     Peak s   Cycle  Max gap s"
            )?;
            for g in &activity.groups {
                let cycle = g.peak_cycle.map_or_else(|| "-".into(), |n| n.to_string());
                writeln!(
                    out,
                    "{:10.3} {:10.3} {:7} {:10.3} {:10.3} {:7} {:10.3}",
                    g.first_ms as f64 / 1000.,
                    g.last_ms as f64 / 1000.,
                    g.last_tick - g.first_tick + 1,
                    g.peak_pct,
                    g.peak_ms as f64 / 1000.,
                    cycle,
                    g.max_gap_ms as f64 / 1000.
                )?;
            }
        }
        if activity.total_groups > activity.groups.len() {
            writeln!(
                out,
                "Showing the first {} groups. Totals include all groups.",
                activity.groups.len()
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use darcbench_report::event_log::{TickGap, TimeWindow};

    #[test]
    fn tiny_and_missing_do_not_become_zero() {
        assert_eq!(extreme(None, 1, false), "-");
        let q = Some(ObservedRange {
            n: 1,
            min: 0.,
            max: 1e-6,
        });
        assert_eq!(extreme(q, 2, true), "0*");
        assert_eq!(extreme(q, 1, false), "1e-6");
    }

    #[test]
    fn print_cycle_minima_separately_from_bucket_peaks() {
        let t = TelemetryTimeline {
            ticks: 48,
            external_cpu: None,
            duration_ms: 48_000,
            window_ms: 5_000,
            longest_gap: None,
            windows: vec![],
            cycle_rss: Some(darcbench_report::event_log::CycleRssComparison {
                cycles: 12,
                group_cycles: 4,
                min_ticks: 3,
                max_ticks: 5,
                opening_mib: 8.125,
                closing_mib: 28.75,
            }),
        };
        let mut bytes = vec![];
        print(&mut bytes, Some(&t)).unwrap();
        let s = String::from_utf8(bytes).unwrap();
        assert!(s.contains("First 4 cycles   8.125 MiB"));
        assert!(s.contains("Last  4 cycles   28.750 MiB"));
        assert!(s.contains("3 to 5 readings per cycle"));
        assert!(s.contains("allocator reuse"));
        assert!(s.lines().all(|line| line.len() <= 80));
    }

    #[test]
    fn time_coverage_and_extremes_remain_distinct() {
        let mut bytes = Vec::new();
        let t = TelemetryTimeline {
            ticks: 2,
            cycle_rss: None,
            external_cpu: None,
            duration_ms: 10_000,
            window_ms: 5000,
            longest_gap: Some(TickGap {
                start_ms: 1200,
                end_ms: 4200,
            }),
            windows: vec![
                TimeWindow {
                    ticks: 2,
                    cpu_busy_pct: Some(ObservedRange {
                        n: 1,
                        min: 80.,
                        max: 80.,
                    }),
                    cpu_critical_margin_c: Some(ObservedRange {
                        n: 2,
                        min: -0.1,
                        max: 2.,
                    }),
                    partial_margin_ticks: 1,
                    ..Default::default()
                },
                TimeWindow::default(),
            ],
        };
        print(&mut bytes, Some(&t)).unwrap();
        let s = String::from_utf8(bytes).unwrap();
        assert!(s.contains("3.000 s between readings at 1.200 s and 4.200 s"));
        assert!(s.lines().all(|l| l.len() <= 80));
        let rows: Vec<Vec<_>> = s
            .lines()
            .rev()
            .take(2)
            .map(|s| s.split_whitespace().collect())
            .collect();
        assert_eq!(rows[0], ["5", "0", "-", "-", "-", "-", "-", "-", "-"]);
        assert_eq!(
            rows[1],
            ["0", "2", "80.00*", "-", "-", "-", "-", "-0.10*", "-"]
        );
    }
}
