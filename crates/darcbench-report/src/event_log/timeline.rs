//! Fixed-size timeline of recorded observations. Bucket by the time the
//! event was emitted, not by its position in an assumed 1 Hz schedule.
//! Use signed cycle offsets for attribution. They can skip entire ticks.

use super::{
    check_stream, Authenticated, Envelope, Event, ExternalActivity, ExternalThreshold, LogError,
    VerifiedSummary,
};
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

/// Median of the per-cycle RSS minima in the first and last thirds.
/// Uses signed cycle boundaries, independent of the plot's time buckets.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct CycleRssComparison {
    pub cycles: usize,
    /// Number of whole cycles in each of the two groups.
    pub group_cycles: usize,
    pub min_ticks: usize,
    pub max_ticks: usize,
    pub opening_mib: f64,
    pub closing_mib: f64,
}

impl CycleRssComparison {
    fn from_cycles(bundle: &crate::Bundle, rows: &[super::CycleRss]) -> Option<Self> {
        use darcbench_protocol::{metrics::ModuleStatus, RunState};

        let cycles = rows.len();
        let group_cycles = cycles / 3;
        let width = bundle.run.modules.len();
        // A missing attempt can reduce the minimum just by skipping work.
        // Keep the time chart available, but never silently replace a cycle.
        if group_cycles < 3
            || bundle.run.state != RunState::Completed
            || bundle.run.stopped_because.is_some()
            || width == 0
            || cycles.checked_mul(width)? != bundle.modules.len()
            || bundle.modules.iter().enumerate().any(|(index, m)| {
                m.cycle as usize != index / width
                    || m.module != bundle.run.modules[index % width]
                    || m.status != ModuleStatus::Completed
                    || m.error.is_some()
            })
        {
            return None;
        }
        // All scheduled observations *inside* the cycles must be present.
        // Between-cycle ticks belong only to the ordinary time chart.
        let mut min_ticks = usize::MAX;
        let mut max_ticks = 0;
        for (index, row) in rows.iter().enumerate() {
            if row.cycle as usize != index || row.ticks < 3 || row.observed?.samples != row.ticks {
                return None;
            }
            min_ticks = min_ticks.min(row.ticks);
            max_ticks = max_ticks.max(row.ticks);
        }
        let mut values = Vec::with_capacity(group_cycles);
        let mut median = |group: &[super::CycleRss]| {
            values.clear();
            for row in group {
                values.push(row.observed?.min_bytes);
            }
            let (left, center, _) = values.select_nth_unstable(group_cycles / 2);
            // Each reading is a whole KiB, so the midpoint is exact in bytes.
            let bytes = if group_cycles.is_multiple_of(2) {
                u64::midpoint(*left.iter().max()?, *center)
            } else {
                *center
            };
            Some(bytes as f64 / 1_048_576.0)
        };
        Some(Self {
            cycles,
            group_cycles,
            min_ticks,
            max_ticks,
            opening_mib: median(&rows[..group_cycles])?,
            closing_mib: median(&rows[cycles - group_cycles..])?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TelemetryTimeline {
    pub ticks: usize,
    pub duration_ms: u64,
    pub window_ms: u64,
    /// First longest interval between consecutive telemetry emissions.
    pub longest_gap: Option<TickGap>,
    /// Available on complete cycling runs with sufficient RSS coverage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_rss: Option<CycleRssComparison>,
    /// Optional detail at the original telemetry resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_cpu: Option<ExternalActivity>,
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
            cycle_rss: None,
            external_cpu: None,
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
        if let Some(external) = &mut self.external_cpu {
            external.observe(self.ticks, ms, cycle, sample);
        }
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
        self.recording_timeline_with_external_cpu(reader, None)
    }

    /// Select consecutive readings above a display threshold while verifying
    /// the same recording. No readings are filtered out of the timeline.
    pub fn recording_timeline_with_external_cpu(
        &self,
        reader: impl BufRead,
        threshold: Option<ExternalThreshold>,
    ) -> Result<(VerifiedSummary, Option<TelemetryTimeline>), LogError> {
        self.timeline_and_events(reader, threshold, |_, _| {})
    }

    pub(super) fn timeline_and_events(
        &self,
        reader: impl BufRead,
        threshold: Option<ExternalThreshold>,
        mut retain: impl FnMut(Envelope, &[u8]),
    ) -> Result<(VerifiedSummary, Option<TelemetryTimeline>), LogError> {
        let mut timeline = TelemetryTimeline::new(self.run.duration_ms);
        timeline.external_cpu = threshold.map(ExternalActivity::new);
        let mut cycles = self.telemetry.cycle_windows.as_slice();
        let mut previous = None;
        let summary = check_stream(Authenticated(self), reader, |entry, line| {
            if let Event::ModuleTelemetry(tick) = &entry.event {
                timeline.observe(entry.mono_ms, tick, &mut previous, &mut cycles);
            }
            retain(entry, line);
        })?;
        let valid = summary.telemetry_recomputed && timeline.ticks > 0;
        if valid {
            timeline.cycle_rss = CycleRssComparison::from_cycles(self, &summary.agent_rss_by_cycle);
        }
        Ok((summary, valid.then_some(timeline)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn recording(count: u32) -> (crate::Bundle, Vec<super::super::CycleRss>) {
        use darcbench_protocol::{metrics::ModuleStatus, RunState};
        let mut bundle: crate::Bundle = serde_json::from_slice(include_bytes!(
            "../../../../corpus/2026-08/run_091150b5bd82f17a78f8b500771d65c8.json"
        ))
        .unwrap();
        let mut module = bundle.modules[0].clone();
        module.status = ModuleStatus::Completed;
        module.error = None;
        bundle.run.modules = vec![module.module.clone()];
        bundle.run.state = RunState::Completed;
        bundle.run.stopped_because = None;
        bundle.run.cycle_target_minutes = Some(5);
        bundle.modules.clear();
        let mut rows = Vec::new();
        for cycle in 0..count {
            module.cycle = cycle;
            bundle.modules.push(module.clone());
            let ticks = 3 + cycle as usize % 4;
            let bytes = (u64::from(cycle) + 1) << 20;
            rows.push(super::super::CycleRss {
                cycle,
                ticks,
                observed: Some(crate::bundle::AgentRss {
                    samples: ticks,
                    min_bytes: bytes,
                    max_bytes: bytes * 10,
                    first_bytes: Some(bytes * 10),
                    last_bytes: Some(bytes * 10),
                }),
            });
        }
        (bundle, rows)
    }

    #[test]
    fn cycle_minima_get_one_vote_regardless_of_timestamp_count_or_peaks() {
        for (n, width, opening, closing) in
            [(9, 3, 2.0, 8.0), (11, 3, 2.0, 10.0), (14, 4, 2.5, 12.5)]
        {
            let (bundle, mut rows) = recording(n);
            // Cycle order stays fixed. Swap values in the first two
            // cycles to distinguish a median from a middle index.
            let first = rows[0].observed.unwrap().min_bytes;
            rows[0].observed.as_mut().unwrap().min_bytes = rows[1].observed.unwrap().min_bytes;
            rows[1].observed.as_mut().unwrap().min_bytes = first;
            let result = CycleRssComparison::from_cycles(&bundle, &rows).unwrap();
            assert_eq!(
                result,
                CycleRssComparison {
                    cycles: n as usize,
                    group_cycles: width,
                    min_ticks: 3,
                    max_ticks: 6,
                    opening_mib: opening,
                    closing_mib: closing,
                }
            );
        }
        let (b, mut rows) = recording(12);
        for r in &mut rows[..4] {
            let value = u64::MAX - 1023;
            let sample = r.observed.as_mut().unwrap();
            sample.min_bytes = value;
            sample.max_bytes = value;
            sample.first_bytes = Some(value);
            sample.last_bytes = Some(value);
        }
        let observed = CycleRssComparison::from_cycles(&b, &rows).unwrap();
        assert_eq!(observed.opening_mib, (u64::MAX - 1023) as f64 / 1_048_576.);
    }

    #[test]
    fn keep_the_chart_but_omit_the_comparison_after_missing_work_or_ticks() {
        use darcbench_protocol::{metrics::ModuleStatus, RunState};
        let (short, rows) = recording(8);
        assert!(CycleRssComparison::from_cycles(&short, &rows).is_none());
        let (bundle, rows) = recording(9);
        for i in [0, 4, 8] {
            for change in 0..9 {
                let (mut b, mut r) = (bundle.clone(), rows.clone());
                match change {
                    0 => r[i].observed = None,
                    1 => r[i].ticks += 1,
                    2 => {
                        r[i].ticks = 2;
                        r[i].observed.as_mut().unwrap().samples = 2;
                    }
                    3 => r[i].cycle += 1,
                    4 => b.modules[i].status = ModuleStatus::Degraded,
                    5 => b.modules[i].error = Some("interrupted".into()),
                    6 => b.modules[i].cycle += 1,
                    7 => b.modules[i].module.version.push('x'),
                    _ => {
                        b.modules.remove(i);
                    }
                }
                assert!(CycleRssComparison::from_cycles(&b, &r).is_none());
            }
        }
        let mut b = bundle;
        b.run.state = RunState::Cancelled;
        assert!(CycleRssComparison::from_cycles(&b, &rows).is_none());
        b.run.state = RunState::Completed;
        b.run.stopped_because = Some("early".into());
        assert!(CycleRssComparison::from_cycles(&b, &rows).is_none());
        b.run.stopped_because = None;
        b.run.modules.clear();
        assert!(CycleRssComparison::from_cycles(&b, &rows).is_none());
        let json = serde_json::to_value(TelemetryTimeline::new(1)).unwrap();
        assert!(json.get("cycle_rss").is_none());
    }

    fn sample() -> TelemetryEvent {
        serde_json::from_value(
            serde_json::to_value(darcbench_inventory::TelemetrySnapshot::default()).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn consecutive_external_peaks_cross_time_buckets_and_use_signed_tick_indices() {
        let mut t = TelemetryTimeline::new(15_000);
        t.external_cpu = Some(ExternalActivity::new("2.5".parse().unwrap()));
        let mut cycles: &[CycleWindow] = &[
            CycleWindow {
                cycle: 0,
                start: 1,
                end: 2,
            },
            CycleWindow {
                cycle: 1,
                start: 2,
                end: 4,
            },
        ];
        let mut previous = None;
        let mut tick = sample();
        tick.cpu_unavailable = false;
        tick.cpu_external_unavailable = false;
        for (ms, pct) in [
            (0, 3.),
            (4_999, 4.),
            (5_000, 6.),
            (7_001, 2.5),
            (13_000, 8.),
        ] {
            tick.cpu_external_busy_pct = pct;
            t.observe(ms, &tick, &mut previous, &mut cycles);
        }
        assert_eq!(t.ticks, 5);
        let activity = t.external_cpu.unwrap();
        assert_eq!(
            (
                activity.available_ticks,
                activity.above_ticks,
                activity.total_groups
            ),
            (5, 4, 2)
        );
        assert_eq!(activity.groups[0].peak_cycle, Some(1));
        assert_eq!(activity.groups[0].peak_ms, 5000);
        assert_eq!(activity.groups[1].peak_cycle, None);
        assert_eq!(activity.groups[1].first_tick, 4);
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
