//! Fixed-size timeline of recorded observations. Bucket by the time the
//! event was emitted, not by its position in an assumed 1 Hz schedule.
//! Use signed cycle offsets for attribution. They can skip entire ticks.

use super::{check_stream, Authenticated, Envelope, Event, LogError, VerifiedSummary};
use crate::{bundle::CycleWindow, AuthenticatedBundle};
use darcbench_protocol::events::TelemetryEvent;
use serde::Serialize;
use std::io::BufRead;

const MAX_WINDOWS: u64 = 96;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct ObservedRange {
    pub n: usize,
    pub min: f64,
    pub max: f64,
}

fn add(slot: &mut Option<ObservedRange>, value: f64) {
    let range = slot.get_or_insert(ObservedRange {
        n: 0,
        min: value,
        max: value,
    });
    range.n += 1;
    range.min = range.min.min(value);
    range.max = range.max.max(value);
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TimeWindow {
    pub ticks: usize,
    pub first_ms: Option<u64>,
    pub last_ms: Option<u64>,
    /// Zero-based signed cycles. A tick can fall outside every cycle.
    pub first_cycle: Option<u32>,
    pub last_cycle: Option<u32>,
    pub cycle_ticks: usize,
    pub partial_margin_ticks: usize,
    pub cpu_busy_pct: Option<ObservedRange>,
    pub cpu_external_busy_pct: Option<ObservedRange>,
    pub cpu_steal_pct: Option<ObservedRange>,
    pub cpu_freq_mhz: Option<ObservedRange>,
    pub cpu_temp_c: Option<ObservedRange>,
    pub cpu_critical_margin_c: Option<ObservedRange>,
    pub agent_rss_mib: Option<ObservedRange>,
}

impl TimeWindow {
    fn observe(&mut self, ms: u64, cycle: Option<u32>, sample: &TelemetryEvent) {
        self.ticks += 1;
        self.first_ms.get_or_insert(ms);
        self.last_ms = Some(ms);
        if let Some(c) = cycle {
            self.first_cycle.get_or_insert(c);
            self.last_cycle = Some(c);
            self.cycle_ticks += 1;
        }
        if !sample.cpu_unavailable {
            add(&mut self.cpu_busy_pct, sample.cpu_busy_pct);
            add(&mut self.cpu_steal_pct, sample.cpu_steal_pct);
            if !sample.cpu_external_unavailable {
                add(
                    &mut self.cpu_external_busy_pct,
                    sample.cpu_external_busy_pct,
                );
            }
        }
        if let Some(mhz) = sample.cpu_freq_mhz {
            add(&mut self.cpu_freq_mhz, mhz);
        }
        if let Some(temp) = sample.cpu_temp_c {
            add(&mut self.cpu_temp_c, temp);
        }
        if let Some(margin) = sample.cpu_critical_margin_c {
            add(&mut self.cpu_critical_margin_c, margin);
        }
        self.partial_margin_ticks += usize::from(sample.cpu_critical_margin_partial);
        if let Some(bytes) = sample.agent_rss_bytes {
            add(&mut self.agent_rss_mib, bytes as f64 / 1_048_576.);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct TickGap {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TelemetryTimeline {
    pub ticks: usize,
    pub duration_ms: u64,
    pub window_ms: u64,
    /// First longest interval between consecutive telemetry emissions.
    pub longest_gap: Option<TickGap>,
    pub windows: Vec<TimeWindow>,
}

impl TelemetryTimeline {
    fn new(duration_ms: u64) -> Self {
        // Round up to whole seconds. The last window includes its right
        // endpoint, even if the run ended exactly on a boundary.
        let window_ms = duration_ms.div_ceil(MAX_WINDOWS * 1000).max(5) * 1000;
        let count = duration_ms.div_ceil(window_ms).max(1) as usize;
        Self {
            ticks: 0,
            duration_ms,
            window_ms,
            longest_gap: None,
            windows: vec![TimeWindow::default(); count],
        }
    }

    fn observe(
        &mut self,
        ms: u64,
        sample: &TelemetryEvent,
        previous: &mut Option<u64>,
        cycles: &mut &[CycleWindow],
    ) {
        if let Some(start_ms) = previous.replace(ms) {
            if self
                .longest_gap
                .is_none_or(|g| ms - start_ms > g.end_ms - g.start_ms)
            {
                self.longest_gap = Some(TickGap {
                    start_ms,
                    end_ms: ms,
                });
            }
        }
        // The log checker verifies monotonicity and the final timestamp.
        // Never let a malformed log control allocation or unchecked indexing.
        let bucket = (ms.min(self.duration_ms) / self.window_ms) as usize;
        let i = bucket.min(self.windows.len() - 1);
        while cycles.first().is_some_and(|c| c.end <= self.ticks) {
            *cycles = &cycles[1..];
        }
        let cycle = cycles
            .first()
            .filter(|c| c.start <= self.ticks)
            .map(|c| c.cycle);
        self.windows[i].observe(ms, cycle, sample);
        self.ticks += 1;
    }
}

impl AuthenticatedBundle {
    /// Verify the entire recording. A historical log without recomputable
    /// telemetry, or a recording without ticks, cannot yield a timeline.
    pub fn recording_timeline(
        &self,
        reader: impl BufRead,
    ) -> Result<(VerifiedSummary, Option<TelemetryTimeline>), LogError> {
        self.timeline_and_events(reader, |_, _| {})
    }

    pub(super) fn timeline_and_events(
        &self,
        reader: impl BufRead,
        mut retain: impl FnMut(Envelope, &[u8]),
    ) -> Result<(VerifiedSummary, Option<TelemetryTimeline>), LogError> {
        let mut timeline = TelemetryTimeline::new(self.run.duration_ms);
        let mut cycles = self.telemetry.cycle_windows.as_slice();
        let mut previous = None;
        let summary = check_stream(Authenticated(self), reader, |entry, line| {
            if let Event::ModuleTelemetry(tick) = &entry.event {
                timeline.observe(entry.mono_ms, tick, &mut previous, &mut cycles);
            }
            retain(entry, line);
        })?;
        let valid = summary.telemetry_recomputed && timeline.ticks > 0;
        Ok((summary, valid.then_some(timeline)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sample() -> TelemetryEvent {
        serde_json::from_value(
            serde_json::to_value(darcbench_inventory::TelemetrySnapshot::default()).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn bounds_hold_for_subsecond_and_multi_day_recordings() {
        for (ms, width, count) in [
            (0, 5000, 1),
            (1, 5000, 1),
            (4999, 5000, 1),
            (5000, 5000, 1),
            (5001, 5000, 2),
            (480_000, 5000, 96),
            (480_001, 6000, 81),
            (86_400_000, 900_000, 96),
        ] {
            let t = TelemetryTimeline::new(ms);
            assert_eq!((t.window_ms, t.windows.len()), (width, count));
        }
        let t = TelemetryTimeline::new(u64::MAX);
        assert_eq!(t.windows.len(), 96);
    }

    #[test]
    fn endpoints_follow_emission_time_and_empty_windows_survive() {
        let mut t = TelemetryTimeline::new(20_000);
        let mut prev = None;
        let mut cycles: &[CycleWindow] = &[];
        for ms in [0, 4999, 5000, 15_000, 20_000] {
            t.observe(ms, &sample(), &mut prev, &mut cycles);
        }
        let counts: Vec<_> = t.windows.iter().map(|w| w.ticks).collect();
        assert_eq!(counts, [2, 1, 0, 2]);
        assert_eq!(t.windows[2], TimeWindow::default());
        assert_eq!(t.windows[3].last_ms, Some(20_000));
        assert_eq!(
            t.longest_gap,
            Some(TickGap {
                start_ms: 5000,
                end_ms: 15_000
            })
        );
    }

    #[test]
    fn every_tick_matches_direct_grouping_including_ties_and_trailing_partial_windows() {
        let mut s = sample();
        s.cpu_unavailable = false;
        for end in [0, 5_000, 70_809, 479_999, 900_000, 45_000_000, 86_400_000] {
            let mut t = TelemetryTimeline::new(end);
            let mut prev = None;
            let mut cycles: &[CycleWindow] = &[];
            let times: Vec<_> = (0..=300).map(|i| i * end / 300).collect();
            for (i, &ms) in times.iter().enumerate() {
                s.cpu_busy_pct = (i % 101) as f64;
                t.observe(ms, &s, &mut prev, &mut cycles);
            }
            for (i, w) in t.windows.iter().enumerate() {
                let start = i as u64 * t.window_ms;
                let stop = start + t.window_ms;
                let selected: Vec<_> = times
                    .iter()
                    .enumerate()
                    .filter_map(|(j, &ms)| {
                        (ms >= start && (ms < stop || ms == end && ms == stop)).then_some(j % 101)
                    })
                    .collect();
                assert_eq!(selected.len(), w.ticks);
                assert_eq!(
                    w.cpu_busy_pct.map(|q| q.min),
                    selected.iter().min().map(|v| *v as f64)
                );
                assert_eq!(
                    w.cpu_busy_pct.map(|q| q.max),
                    selected.iter().max().map(|v| *v as f64)
                );
            }
        }
    }

    #[test]
    fn signed_tick_index_can_skip_windows_and_cross_empty_cycles() {
        let mut t = TelemetryTimeline::new(10_000);
        let mut prev = None;
        let mut cycles: &[CycleWindow] = &[
            CycleWindow {
                cycle: 0,
                start: 1,
                end: 2,
            },
            CycleWindow {
                cycle: 1,
                start: 2,
                end: 2,
            },
            CycleWindow {
                cycle: 2,
                start: 2,
                end: 4,
            },
        ];
        let mut s = sample();
        s.cpu_unavailable = true;
        s.cpu_external_busy_pct = 12.;
        t.observe(0, &s, &mut prev, &mut cycles);
        s.cpu_unavailable = false;
        s.cpu_external_unavailable = true;
        s.cpu_critical_margin_c = Some(-2.);
        s.cpu_critical_margin_partial = true;
        t.observe(1000, &s, &mut prev, &mut cycles);
        s.cpu_external_unavailable = false;
        s.cpu_external_busy_pct = 0.;
        s.cpu_critical_margin_partial = false;
        s.cpu_critical_margin_c = Some(6.);
        s.cpu_freq_mhz = Some(2300.);
        s.cpu_temp_c = Some(0.);
        for ms in [2000, 3000, 4000] {
            t.observe(ms, &s, &mut prev, &mut cycles);
        }
        let w = &t.windows[0];
        assert_eq!(
            (w.first_cycle, w.last_cycle, w.cycle_ticks),
            (Some(0), Some(2), 3)
        );
        assert_eq!(w.cpu_busy_pct.unwrap().n, 4);
        assert_eq!(
            w.cpu_external_busy_pct,
            Some(ObservedRange {
                n: 3,
                min: 0.,
                max: 0.
            })
        );
        assert_eq!(
            w.cpu_temp_c,
            Some(ObservedRange {
                n: 3,
                min: 0.,
                max: 0.
            })
        );
        assert_eq!(w.cpu_freq_mhz.unwrap().n, 3);
        assert_eq!(w.partial_margin_ticks, 1);
        assert_eq!(w.cpu_critical_margin_c.unwrap().min, -2.);
        assert_eq!(t.longest_gap.unwrap().start_ms, 0);
        assert_eq!(t.windows[1].cycle_ticks, 0);
    }
}
