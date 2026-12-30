//! Accumulate the agent's summary while full observations go to the event
//! log. Replay independently derives the summary with the same accumulator
//! as `TelemetrySummary::from_samples`.

use darcbench_inventory::TelemetrySnapshot;
use darcbench_protocol::{events::CgroupCpuInterval, ModuleResult};
use darcbench_scoring::SustainedOutcome;

use crate::bundle::{AgentRss, CgroupCpuSummary, CycleWindow, ProcfsSamples};
use crate::diagnosis::{diagnose_series, DiagnosisTick, Observation};
use crate::{SustainedDiagnosis, TelemetrySummary};

/// Cycle membership is known only after scoring. Keep one small observation
/// per scheduled tick so gaps and intervals spanning a boundary stay in place.
#[derive(Debug, Default)]
pub struct TelemetrySeries {
    ticks: Vec<DiagnosisTick>,
    totals: TelemetrySummary,
    cpu_samples: usize,
    external_samples: usize,
    margins: usize,
    load_max: Option<f64>,
    cgroup_overflow: bool,
}

impl TelemetrySeries {
    /// The next half-open cycle boundary, including ticks with missing data.
    pub fn len(&self) -> usize {
        self.ticks.len()
    }

    /// A run can stop before its first observation.
    pub fn is_empty(&self) -> bool {
        self.ticks.is_empty()
    }

    /// Fold each field over its own coverage, in event order. CPU means hold
    /// sums until finalisation so division rounds just once, as in replay.
    pub fn record(&mut self, s: &TelemetrySnapshot) {
        let first = self.is_empty();
        self.ticks.push(s.diagnosis_tick());
        let t = &mut self.totals;
        if first {
            t.cpu_freq_mhz_first = s.cpu_freq_mhz;
            t.procfs_samples = Some(ProcfsSamples::default());
        }
        t.cpu_freq_mhz_last = s.cpu_freq_mhz;
        if !s.cpu_unavailable {
            if self.cpu_samples == 0 {
                // Match the sign of zero used by Iterator::sum::<f64>().
                t.cpu_busy_pct_mean = -0.0;
                t.cpu_steal_pct_mean = -0.0;
                t.cpu_iowait_pct_mean = -0.0;
            }
            self.cpu_samples += 1;
            t.cpu_busy_pct_mean += s.cpu_busy_pct;
            t.cpu_steal_pct_mean += s.cpu_steal_pct;
            t.cpu_iowait_pct_mean += s.cpu_iowait_pct;
            t.cpu_steal_pct_max = t.cpu_steal_pct_max.max(s.cpu_steal_pct);
            if !s.cpu_external_unavailable {
                self.external_samples += 1;
                t.cpu_external_busy_pct_max =
                    t.cpu_external_busy_pct_max.max(s.cpu_external_busy_pct);
            }
        }
        if let Some(reading) = s.procfs {
            if let Some(counts) = &mut t.procfs_samples {
                counts.load1 += usize::from(reading.load1);
                counts.memory += usize::from(reading.memory);
                counts.swap += usize::from(reading.swap);
            }
        } else {
            t.procfs_samples = None;
        }
        if s.procfs.is_none_or(|p| p.load1) {
            self.load_max = Some(self.load_max.map_or(s.load1, |v| v.max(s.load1)));
        }
        if s.procfs.is_none_or(|p| p.memory) {
            t.mem_used_bytes_max = t.mem_used_bytes_max.max(s.mem_used_bytes);
        }
        if s.procfs.is_none_or(|p| p.swap) {
            t.swap_used_bytes_max = t.swap_used_bytes_max.max(s.swap_used_bytes);
        }

        // Endpoints are the first and last ticks, even if unreadable.
        if let Some(n) = s.agent_rss_bytes {
            let rss = t.agent_rss.get_or_insert(AgentRss {
                samples: 0,
                min_bytes: n,
                max_bytes: n,
                first_bytes: first.then_some(n),
                last_bytes: None,
            });
            rss.samples += 1;
            rss.min_bytes = rss.min_bytes.min(n);
            rss.max_bytes = rss.max_bytes.max(n);
        }
        if let Some(rss) = &mut t.agent_rss {
            rss.last_bytes = s.agent_rss_bytes;
        }
        if let Some(temp) = s.cpu_temp_c {
            t.cpu_temp_c_max = Some(t.cpu_temp_c_max.map_or(temp, |v| v.max(temp)));
        }
        if let Some(margin) = s.cpu_critical_margin_c {
            self.margins += 1;
            t.cpu_critical_margin_c_min = Some(
                t.cpu_critical_margin_c_min
                    .map_or(margin, |v| v.min(margin)),
            );
        }
        t.cpu_critical_margin_partial |= s.cpu_critical_margin_partial;
        if let Some(reading) = s.cpu_core_coverage {
            let total = t.cpu_core_coverage.get_or_insert(reading);
            total.alarm |= reading.alarm;
            total.at_max |= reading.at_max;
        }
        if let Some(psi) = s.psi_cpu_some_avg10 {
            t.psi_cpu_some_avg10_max = Some(t.psi_cpu_some_avg10_max.map_or(psi, |v| v.max(psi)));
        }
        if let Some(delta) = s.cgroup_cpu {
            if !self.cgroup_overflow {
                self.cgroup_overflow = add_interval(&mut t.cgroup_cpu, delta).is_none();
            }
        }
    }

    /// Use the same complete cycles as the signed retention comparison.
    pub fn finish(
        self,
        sustained: Option<&SustainedOutcome>,
        modules: &[ModuleResult],
        cycle_windows: Vec<CycleWindow>,
    ) -> (TelemetrySummary, Option<SustainedDiagnosis>) {
        let diagnosis = diagnose_series(sustained, modules, &self.ticks, &cycle_windows);
        let mut summary = self.totals;
        summary.samples = self.ticks.len();
        summary.cycle_windows = cycle_windows;
        if summary.samples > 0 {
            summary.cpu_samples = Some(self.cpu_samples);
            summary.cpu_external_samples = Some(self.external_samples);
            summary.cpu_critical_margin_samples = Some(self.margins);
        }
        if self.cpu_samples > 0 {
            let n = self.cpu_samples as f64;
            summary.cpu_busy_pct_mean /= n;
            summary.cpu_steal_pct_mean /= n;
            summary.cpu_iowait_pct_mean /= n;
        }
        summary.load1_max = self.load_max.unwrap_or_default();
        summary.cgroup_cpu = summary
            .cgroup_cpu
            .filter(|t| !self.cgroup_overflow && t.elapsed_usec > 0);
        (summary, diagnosis)
    }
}

// Mandatory counter overflow invalidates the whole aggregate. Missing or
// overflowing optional counters only invalidate their own total.
fn add_interval(total: &mut Option<CgroupCpuSummary>, d: CgroupCpuInterval) -> Option<()> {
    let t = total.get_or_insert(CgroupCpuSummary {
        intervals: 0,
        elapsed_usec: 0,
        usage_usec: 0,
        periods: Some(0),
        throttled_periods: Some(0),
        throttled_usec: Some(0),
    });
    t.intervals += 1;
    t.elapsed_usec = t.elapsed_usec.checked_add(d.elapsed_usec)?;
    t.usage_usec = t.usage_usec.checked_add(d.usage_usec)?;
    let add = |a: Option<u64>, b: Option<u64>| a?.checked_add(b?);
    t.periods = add(t.periods, d.periods);
    t.throttled_periods = add(t.throttled_periods, d.throttled_periods);
    t.throttled_usec = add(t.throttled_usec, d.throttled_usec);
    Some(())
}

#[cfg(test)]
// Encoding failures are test failures.
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::diagnosis::{diagnose_cycles, SustainedSignal};
    use darcbench_protocol::events::{CoreCoverage, ProcfsReadings};

    fn compare(
        ticks: &[TelemetrySnapshot],
        sustained: Option<&SustainedOutcome>,
        modules: &[ModuleResult],
        windows: Vec<CycleWindow>,
    ) -> Option<SustainedDiagnosis> {
        let mut series = TelemetrySeries::default();
        assert!(series.is_empty());
        for (i, tick) in ticks.iter().enumerate() {
            assert_eq!(series.len(), i);
            series.record(tick);
        }
        assert_eq!(series.is_empty(), ticks.is_empty());
        let mut summary = TelemetrySummary::from_samples(ticks);
        summary.cycle_windows = windows.clone();
        let diagnosis = diagnose_cycles(sustained, modules, ticks, &windows);
        let result = series.finish(sustained, modules, windows);
        let expected = (summary, diagnosis);
        assert_eq!(result, expected);
        // Floating-point equality alone would miss a change in signed zero.
        assert_eq!(
            serde_json::to_vec(&result).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        result.1
    }

    fn interval(n: u64) -> CgroupCpuInterval {
        CgroupCpuInterval {
            elapsed_usec: n,
            usage_usec: n,
            periods: Some(n),
            throttled_periods: Some(0),
            throttled_usec: Some(0),
        }
    }

    #[test]
    fn mixed_coverage_and_scheduled_endpoints_match_the_full_series() {
        let mut samples: Vec<_> = (0..513u64)
            .map(|i| TelemetrySnapshot {
                cpu_busy_pct: (i % 17) as f64 / 0.3,
                cpu_steal_pct: (i % 13) as f64 / 3.0,
                cpu_iowait_pct: (i % 9) as f64 / 7.0,
                cpu_external_busy_pct: if i.is_multiple_of(7) { 99.0 } else { 0.5 },
                cpu_external_unavailable: i.is_multiple_of(7),
                cpu_unavailable: i.is_multiple_of(5),
                cpu_freq_mhz: (!i.is_multiple_of(4)).then_some(2200.0 + i as f64),
                cpu_temp_c: i.is_multiple_of(3).then_some(40.0 + (i % 20) as f64),
                cpu_critical_margin_c: i.is_multiple_of(2).then_some(80.0 - (i % 51) as f64),
                cpu_critical_margin_partial: i == 11,
                cpu_core_coverage: Some(CoreCoverage {
                    channels: 8,
                    alarm: i == 3,
                    at_max: i == 15,
                }),
                agent_rss_bytes: (!i.is_multiple_of(4)).then_some((i + 1) * 4096),
                load1: i as f64 / 10.0,
                mem_used_bytes: i * 4096,
                swap_used_bytes: i * 1024,
                psi_cpu_some_avg10: i.is_multiple_of(3).then_some(i as f64 / 10.0),
                procfs: Some(ProcfsReadings {
                    load1: !i.is_multiple_of(4),
                    memory: !i.is_multiple_of(3),
                    swap: !i.is_multiple_of(2),
                }),
                cgroup_cpu: i.is_multiple_of(5).then_some(interval(i)),
                ..Default::default()
            })
            .collect();
        for end in [0, 1, 2, 5, 11, 33, 257, samples.len()] {
            compare(&samples[..end], None, &[], vec![]);
        }
        samples[10].procfs = None;
        compare(&samples[1..], None, &[], vec![]);
        let signed_zero = TelemetrySnapshot {
            cpu_busy_pct: -0.0,
            cpu_steal_pct: -0.0,
            cpu_iowait_pct: -0.0,
            load1: -0.0,
            agent_rss_bytes: Some(8192),
            ..Default::default()
        };
        compare(&[signed_zero], None, &[], vec![]);
    }

    #[test]
    fn counter_overflow_or_absence_cannot_be_undone_by_a_later_interval() {
        for delta in [
            CgroupCpuInterval {
                elapsed_usec: u64::MAX,
                ..interval(1)
            },
            CgroupCpuInterval {
                usage_usec: u64::MAX,
                ..interval(1)
            },
            CgroupCpuInterval {
                periods: Some(u64::MAX),
                throttled_usec: None,
                ..interval(1)
            },
            CgroupCpuInterval {
                periods: None,
                throttled_periods: None,
                ..interval(1)
            },
        ] {
            let ticks = [interval(3), delta, interval(4)].map(|d| TelemetrySnapshot {
                cgroup_cpu: Some(d),
                ..Default::default()
            });
            compare(&ticks, None, &[], vec![]);
        }
    }

    #[test]
    fn cycle_offsets_survive_gaps_and_whole_run_signals_include_outside_ticks() {
        let b = crate::evidence::io_tests::endurance_bundle(2);
        let card = darcbench_scoring::ScoringModel::current().score_run(b.run.profile, &b.modules);
        let mut ticks = vec![
            TelemetrySnapshot {
                cpu_freq_mhz: Some(2000.0),
                cpu_temp_c: Some(40.0),
                ..Default::default()
            };
            10
        ];
        ticks[5].cgroup_cpu = Some(CgroupCpuInterval {
            throttled_usec: Some(3),
            ..interval(10)
        });
        ticks[6].cpu_unavailable = true;
        ticks[7].cpu_interval_ticks = Some(2);
        ticks[7].cpu_steal_pct = 50.0;
        ticks[7].cpu_temp_c = Some(80.0);
        let mut windows = vec![
            CycleWindow {
                cycle: 0,
                start: 1,
                end: 5,
            },
            CycleWindow {
                cycle: 1,
                start: 6,
                end: 10,
            },
        ];
        let check =
            |windows| compare(&ticks, card.sustained.as_ref(), &b.modules, windows).unwrap();
        let e = check(windows.clone()).evidence;
        assert_eq!(e.steal_pct_closing, 0.0);
        assert_eq!(e.temperature_rise_c, Some(10.0));
        // The recovered interval still contributes to whole-run variation.
        let values = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 50.0, 0.0, 0.0];
        let mean = values.iter().sum::<f64>() / 9.0;
        let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / 8.0;
        assert_eq!(e.steal_pct_stddev, variance.sqrt());
        assert_eq!(
            e.signals,
            [
                SustainedSignal::TemperatureRose,
                SustainedSignal::StealVariable,
                SustainedSignal::CgroupThrottled
            ]
        );
        windows[0].end = 1;
        assert_eq!(check(windows).evidence.steal_windows_available, Some(false));
    }

    #[test]
    fn retaining_a_tick_costs_at_most_one_sixth_of_a_snapshot() {
        assert!(size_of::<DiagnosisTick>() * 6 <= size_of::<TelemetrySnapshot>());
    }
}
