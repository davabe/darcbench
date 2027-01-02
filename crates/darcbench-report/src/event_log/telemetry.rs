//! Check each signed tick as it arrives. Semantic failures stay pending
//! until the reader has checked the wire digest and the attempt sequence.

use super::{Bundle, CycleRss, LogError, RunState, TelemetrySnapshot};
use crate::bundle::{
    totals::{RssReadings, Totals},
    CycleWindow,
};
use crate::diagnosis::{diagnose_series, DiagnosisTick, Observation};

#[derive(Default)]
pub(super) struct Review {
    summary: Totals,
    counters: Counters,
    thermal: Thermal,
    invalid: bool,
    core_source: Option<bool>,
    changed_source: bool,
    diagnosis: Vec<DiagnosisTick>,
    rss: CycleReadings,
}

impl Review {
    pub(super) fn observe(&mut self, bundle: &Bundle, index: usize, tick: &TelemetrySnapshot) {
        self.summary.observe(tick);
        self.invalid |= !self.counters.observe(tick) || !self.thermal.observe(tick);
        let core = tick.cpu_core_coverage.is_some();
        self.changed_source |= *self.core_source.get_or_insert(core) != core
            || tick
                .cpu_core_coverage
                .is_some_and(|c| bundle.environment.cpu.physical_cores != Some(c.channels));
        if bundle.scores.sustained.is_some() {
            self.diagnosis.push(tick.diagnosis_tick());
        }
        if bundle.telemetry.agent_rss.is_some() {
            self.rss
                .observe(&bundle.telemetry.cycle_windows, index, tick.agent_rss_bytes);
        }
    }

    pub(super) fn matches_core_source(&self, declared: bool) -> bool {
        !self.changed_source && self.core_source.is_none_or(|observed| observed == declared)
    }

    pub(super) fn finish(mut self, bundle: &Bundle) -> Result<Vec<CycleRss>, LogError> {
        let mut summary = self.summary.finish();
        let windows = &bundle.telemetry.cycle_windows;
        summary.cycle_windows.clone_from(windows);
        if self.invalid
            || (self.thermal.stopped && bundle.run.state == RunState::Completed)
            || summary != bundle.telemetry
        {
            return Err(LogError::Telemetry);
        }
        if diagnose_series(
            bundle.scores.sustained.as_ref(),
            &bundle.modules,
            &self.diagnosis,
            windows,
        ) != bundle.sustained_diagnosis
        {
            return Err(LogError::Diagnosis);
        }
        if bundle.telemetry.agent_rss.is_some() {
            self.rss.advance(windows, summary.samples);
        }
        Ok(self.rss.rows)
    }
}

#[derive(Default)]
struct CycleReadings {
    rows: Vec<CycleRss>,
    current: RssReadings,
}

impl CycleReadings {
    // The caller checks the signed ranges before exposing any rows. Advance
    // by real windows, never by a declared tick count or cycle number.
    fn advance(&mut self, windows: &[CycleWindow], index: usize) {
        while let Some(window) = windows.get(self.rows.len()) {
            if window.end > index {
                break;
            }
            self.rows.push(CycleRss {
                cycle: window.cycle,
                ticks: window.end.saturating_sub(window.start),
                observed: std::mem::take(&mut self.current).finish(),
            });
        }
    }

    fn observe(&mut self, windows: &[CycleWindow], index: usize, reading: Option<u64>) {
        self.advance(windows, index);
        if windows
            .get(self.rows.len())
            .is_some_and(|w| w.start <= index)
        {
            self.current.observe(reading);
        }
    }
}

/// Check the process share independently in seconds. The producer uses
/// checked integer cross-products to avoid rounding at guard thresholds.
fn valid_cpu_time(sample: &TelemetrySnapshot) -> bool {
    let Some(t) = sample.cpu_time else {
        return sample.cpu_external_unavailable;
    };
    if sample.cpu_interval_ticks.is_none()
        || sample.cpu_external_unavailable
        || t.elapsed_ns == 0
        || t.online_cpus == 0
        || t.ticks_per_second == 0
        || t.total_ticks == 0
        || t.busy_ticks
            .checked_add(t.steal_ticks)
            .and_then(|v| v.checked_add(t.iowait_ticks))
            .is_none_or(|v| v > t.total_ticks)
    {
        return false;
    }
    let pct = |ticks| 100.0 * ticks as f64 / t.total_ticks as f64;
    let busy = pct(t.busy_ticks);
    let capacity = t.elapsed_ns as f64 * 1e-9 * f64::from(t.online_cpus);
    let own = t.process_ticks as f64 / f64::from(t.ticks_per_second);
    let residual = (busy - 100.0 * own / capacity).max(0.0);
    // Absolute error in percentage points. Subtraction near zero makes
    // a relative tolerance unsuitable.
    let same = |a: f64, b: f64| (a - b).abs() <= 128.0 * f64::EPSILON * 100.0;
    same(sample.cpu_busy_pct, busy)
        && same(sample.cpu_iowait_pct, pct(t.iowait_ticks))
        && same(sample.cpu_steal_pct, pct(t.steal_ticks))
        && same(sample.cpu_external_busy_pct, residual)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Clock {
    Legacy,
    Timed(u32),
}

#[derive(Default)]
struct Counters {
    missed: u32,
    procfs: Option<bool>,
    clock: Option<Clock>,
}

impl Counters {
    // The sampler takes a baseline before the first recorded tick. A delta
    // can bridge failed reads but cannot extend across a successful reading.
    fn observe(&mut self, sample: &TelemetrySnapshot) -> bool {
        let has_procfs = *self.procfs.get_or_insert(sample.procfs.is_some());
        if sample
            .agent_rss_bytes
            .is_some_and(|n| n == 0 || !n.is_multiple_of(1024))
        {
            return false;
        }
        if sample.procfs.is_some() != has_procfs {
            return false;
        }
        if let Some(observed) = sample.procfs {
            if !sample.load1.is_finite()
                || sample.load1 < 0.0
                || (!observed.load1 && sample.load1 != 0.0)
                || observed.memory != (sample.mem_total_bytes > 0)
                || (!observed.swap && sample.swap_used_bytes != 0)
            {
                return false;
            }
        }
        // A run can start with any number of missing readings. Once an
        // available residual lacks a clock, a later timed one is just as
        // inconsistent as losing the clock after a timed reading.
        if sample.cpu_time.is_some() || !sample.cpu_external_unavailable {
            let mode = match sample.cpu_time {
                Some(interval) if valid_cpu_time(sample) => Clock::Timed(interval.ticks_per_second),
                Some(_) => return false,
                None => Clock::Legacy,
            };
            if *self.clock.get_or_insert(mode) != mode {
                return false;
            }
        }
        let busy = sample.cpu_busy_pct;
        let residual = sample.cpu_external_busy_pct;
        let steal = sample.cpu_steal_pct;
        let wait = sample.cpu_iowait_pct;
        let rates = [busy, residual, steal, wait];
        if rates.iter().any(|v| !(0.0..=100.0).contains(v))
            || busy + steal + wait > 100.0 * (1.0 + 8.0 * f64::EPSILON)
            || residual > busy
            || (sample.cpu_unavailable && rates.iter().any(|&v| v != 0.0))
            || (sample.cpu_external_unavailable && residual != 0.0)
            || sample.mem_used_bytes > sample.mem_total_bytes
        {
            return false;
        }
        if (sample.disk_unavailable
            && (sample.disk_read_bytes_per_s != 0 || sample.disk_write_bytes_per_s != 0))
            || (sample.net_unavailable
                && (sample.net_rx_bytes_per_s != 0 || sample.net_tx_bytes_per_s != 0))
        {
            return false;
        }
        if let Some(span) = sample.cpu_interval_ticks {
            if span == 0 || sample.cpu_unavailable || span > self.missed.saturating_add(1) {
                return false;
            }
        }
        self.missed = if sample.cpu_unavailable {
            self.missed.saturating_add(1)
        } else {
            0
        };
        true
    }
}

/// A stop is legal only on the final watchdog tick of an interrupted run.
#[derive(Default)]
struct Thermal {
    hot: u32,
    stopped: bool,
}

impl Thermal {
    fn observe(&mut self, sample: &TelemetrySnapshot) -> bool {
        if self.stopped {
            return false;
        }
        if sample.cpu_temp_c.is_some_and(|temp| temp >= 100.0) {
            self.hot += 1;
        } else {
            self.hot = 0;
        }
        let core_stop = sample.cpu_core_coverage.is_some_and(|coverage| {
            coverage.must_stop(
                sample.cpu_temp_c,
                sample.cpu_critical_margin_c,
                sample.cpu_critical_margin_partial,
                false,
            )
        });
        self.stopped = core_stop
            || self.hot == 30
            || sample
                .cpu_critical_margin_c
                .is_some_and(|margin| margin <= 0.0);
        true
    }
}

#[cfg(test)]
pub(super) fn valid_counter_intervals(samples: &[TelemetrySnapshot]) -> bool {
    let mut counters = Counters::default();
    samples.iter().all(|s| counters.observe(s))
}

#[cfg(test)]
pub(super) fn thermal_stop_consistent(samples: &[TelemetrySnapshot], state: RunState) -> bool {
    let mut thermal = Thermal::default();
    samples.iter().all(|s| thermal.observe(s)) && (!thermal.stopped || state != RunState::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::AgentRss;

    #[test]
    fn gaps_empty_windows_and_missing_endpoints_do_not_share_rss() {
        let windows = [(0, 0), (1, 4), (4, 4), (5, 7), (8, 8), (8, 8)]
            .into_iter()
            .enumerate()
            .map(|(i, (start, end))| CycleWindow {
                cycle: i as u32,
                start,
                end,
            })
            .collect::<Vec<_>>();
        let mut rss = CycleReadings::default();
        let readings = [
            Some(1024),
            None,
            Some(2048),
            None,
            Some(8192),
            Some(4096),
            Some(3072),
            Some(8192),
        ];
        for (i, reading) in readings.into_iter().enumerate() {
            rss.observe(&windows, i, reading);
        }
        rss.advance(&windows, readings.len());
        assert_eq!(rss.rows.len(), windows.len());
        for (row, window) in rss.rows.iter().zip(&windows) {
            assert_eq!(row.cycle, window.cycle);
            assert_eq!(row.ticks, window.end - window.start);
            if row.ticks == 0 {
                assert!(row.observed.is_none());
            }
        }
        assert_eq!(
            rss.rows[1].observed,
            Some(AgentRss {
                samples: 1,
                min_bytes: 2048,
                max_bytes: 2048,
                first_bytes: None,
                last_bytes: None,
            })
        );
        assert_eq!(
            rss.rows[3].observed,
            Some(AgentRss {
                samples: 2,
                min_bytes: 3072,
                max_bytes: 4096,
                first_bytes: Some(4096),
                last_bytes: Some(3072),
            })
        );
    }
}
