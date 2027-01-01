//! Optional detail for residual CPU activity within a checked timeline.
//! Count observations before windowing. Retaining a bounded prefix keeps
//! memory usage independent of the duration and number of crossings.

use darcbench_protocol::events::TelemetryEvent;
use serde::Serialize;
use std::str::FromStr;

const MAX_GROUPS: usize = 256;

/// A user-selected display filter in host CPU percentage points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExternalThreshold(f64);

impl FromStr for ExternalThreshold {
    type Err = &'static str;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        input
            .parse::<f64>()
            .ok()
            .filter(|x| (0.0..=100.0).contains(x))
            .map(Self)
            .ok_or("expected a percentage from 0 to 100")
    }
}

/// Adjacent telemetry events above the threshold. Tick indices are zero-based
/// and inclusive. Event timestamps cannot establish continuous activity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExternalGroup {
    pub first_tick: usize,
    pub last_tick: usize,
    pub first_ms: u64,
    pub last_ms: u64,
    /// Largest separation within the group. Zero for a single reading.
    pub max_gap_ms: u64,
    /// Earliest observation at the highest unrounded value.
    pub peak_tick: usize,
    pub peak_ms: u64,
    pub peak_pct: f64,
    pub peak_cycle: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ExternalActivity {
    pub above_pct: f64,
    pub available_ticks: usize,
    pub above_ticks: usize,
    pub total_groups: usize,
    /// First 256 groups, in recorded order. Counts cover the whole log.
    pub groups: Vec<ExternalGroup>,
    #[serde(skip)]
    active: bool,
}

impl ExternalActivity {
    pub(super) fn new(threshold: ExternalThreshold) -> Self {
        Self {
            above_pct: threshold.0,
            available_ticks: 0,
            above_ticks: 0,
            total_groups: 0,
            groups: Vec::new(),
            active: false,
        }
    }

    pub(super) fn observe(
        &mut self,
        tick: usize,
        ms: u64,
        cycle: Option<u32>,
        sample: &TelemetryEvent,
    ) {
        if sample.cpu_unavailable || sample.cpu_external_unavailable {
            self.active = false;
            return;
        }
        self.available_ticks += 1;
        let pct = sample.cpu_external_busy_pct;
        if pct <= self.above_pct {
            self.active = false;
            return;
        }
        self.above_ticks += 1;
        if !self.active {
            self.active = true;
            self.total_groups += 1;
            if self.total_groups <= MAX_GROUPS {
                self.groups.push(ExternalGroup {
                    first_tick: tick,
                    last_tick: tick,
                    first_ms: ms,
                    last_ms: ms,
                    max_gap_ms: 0,
                    peak_tick: tick,
                    peak_ms: ms,
                    peak_pct: pct,
                    peak_cycle: cycle,
                });
            }
        } else if self.total_groups <= MAX_GROUPS {
            if let Some(group) = self.groups.last_mut() {
                group.max_gap_ms = group.max_gap_ms.max(ms.saturating_sub(group.last_ms));
                group.last_ms = ms;
                group.last_tick = tick;
                if pct > group.peak_pct {
                    group.peak_pct = pct;
                    group.peak_ms = ms;
                    group.peak_tick = tick;
                    group.peak_cycle = cycle;
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn reading(pct: f64) -> TelemetryEvent {
        let mut event: TelemetryEvent = serde_json::from_value(
            serde_json::to_value(darcbench_inventory::TelemetrySnapshot::default()).unwrap(),
        )
        .unwrap();
        event.cpu_unavailable = false;
        event.cpu_external_unavailable = false;
        event.cpu_external_busy_pct = pct;
        event
    }

    #[test]
    fn accept_only_finite_percentages() {
        for bad in ["", "-0.001", "NaN", "inf", "-inf", "100.01", "1e400", "5%"] {
            assert!(bad.parse::<ExternalThreshold>().is_err(), "{bad}");
        }
        for ok in ["0", "0.25", "4.5", "100"] {
            assert_eq!(
                ok.parse::<ExternalThreshold>().unwrap().0,
                ok.parse::<f64>().unwrap()
            );
        }
    }

    #[test]
    fn ties_missing_values_gaps_and_exact_boundary() {
        let mut a = ExternalActivity::new("4.25".parse().unwrap());
        let mut no_external = reading(99.0);
        no_external.cpu_external_unavailable = true;
        let mut no_cpu = reading(99.0);
        no_cpu.cpu_unavailable = true;
        a.observe(0, 1, Some(0), &reading(4.25));
        a.observe(1, 1, Some(0), &reading(4.2501));
        a.observe(2, 5, Some(1), &reading(11.0));
        a.observe(3, 90_005, Some(2), &reading(11.0));
        a.observe(4, 90_005, Some(2), &no_cpu);
        a.observe(5, 90_005, None, &reading(7.0));
        a.observe(6, 90_006, None, &no_external);
        a.observe(7, 90_007, Some(3), &reading(9.0));
        a.observe(8, 90_008, Some(3), &reading(4.25));
        a.observe(9, 90_009, Some(3), &reading(4.5));
        assert_eq!(
            (a.available_ticks, a.above_ticks, a.total_groups),
            (8, 6, 4)
        );
        assert_eq!(a.groups.len(), 4);
        assert_eq!(
            a.groups[0],
            ExternalGroup {
                first_tick: 1,
                last_tick: 3,
                first_ms: 1,
                last_ms: 90_005,
                max_gap_ms: 90_000,
                peak_tick: 2,
                peak_ms: 5,
                peak_pct: 11.0,
                peak_cycle: Some(1),
            }
        );
        assert_eq!(a.groups[1].peak_cycle, None);
        assert_eq!(a.groups[1].max_gap_ms, 0);
        assert_eq!(a.groups[2].first_tick, 7);
        assert_eq!(a.groups[3].last_tick, 9);
        assert!(serde_json::to_value(&a).unwrap().get("active").is_none());
    }

    #[test]
    fn overflow_groups_cannot_extend_the_last_retained_peak() {
        let mut a = ExternalActivity::new("0".parse().unwrap());
        for i in 0..300 {
            let peak = if i < 256 { 1.0 } else { 99.0 };
            for (j, pct) in [0., 1., peak].into_iter().enumerate() {
                let tick = i * 3 + j;
                a.observe(tick, tick as u64, None, &reading(pct));
            }
        }
        assert_eq!(
            (a.available_ticks, a.above_ticks, a.total_groups),
            (900, 600, 300)
        );
        assert_eq!(a.groups.len(), 256);
        let g = a.groups.last().unwrap();
        assert_eq!((g.first_tick, g.last_tick, g.peak_pct), (766, 767, 1.));
    }
}
