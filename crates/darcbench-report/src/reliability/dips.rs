//! Check for temporary drops that the opening and closing medians can hide.
//! Work on the same complete cycles as sustained scoring, without feeding
//! these observations back into admission, repetition policy or scores.

use darcbench_protocol::Direction;
use darcbench_scoring::sustained::{retention_window_width, RETENTION_FLOOR};
use serde::Serialize;

use super::{median_in_place, performance_ratio, Point};

/// At least three complete cycles must contribute to the opening median.
pub const MIN_CYCLES_FOR_DIPS: usize = 9;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CycleDips {
    pub opening_cycles: usize,
    pub later_cycles: usize,
    pub threshold: f64,
    /// Includes eligible series with zero observations below the threshold.
    pub rows: Vec<DipSeries>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DipSeries {
    pub key: String,
    pub opening_median: f64,
    /// Later complete cycles with a usable observation for this metric.
    pub checked: usize,
    pub below: usize,
    /// Earliest longest stretch. Never bridge a missing cycle or value.
    pub longest: Option<CycleRange>,
    /// Earliest minimum performance ratio among the checked cycles.
    pub worst_cycle: u32,
    pub worst_ratio: f64,
    /// At least one of the contributing results was degraded.
    pub includes_degraded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CycleRange {
    pub first: u32,
    pub last: u32,
}

impl DipSeries {
    /// Keep a low observation visibly below the threshold after rounding.
    pub fn low_percent(&self) -> String {
        if self.worst_ratio < 0.0001 {
            "<0.01%".into()
        } else if self.worst_ratio < RETENTION_FLOOR
            && self.worst_ratio * 100.0 >= RETENTION_FLOOR * 100.0 - 0.005
        {
            format!("<{:.2}%", RETENTION_FLOOR * 100.0)
        } else {
            format!("{:.2}%", self.worst_ratio * 100.0)
        }
    }
}

impl CycleDips {
    pub(super) fn from_rows(complete: &[u32], mut rows: Vec<DipSeries>) -> Option<Self> {
        if rows.is_empty() {
            return None;
        }
        rows.sort_unstable_by(|a, b| {
            b.below
                .cmp(&a.below)
                .then_with(|| a.worst_ratio.total_cmp(&b.worst_ratio))
                .then_with(|| a.key.cmp(&b.key))
        });
        let opening_cycles = retention_window_width(complete.len());
        Some(Self {
            opening_cycles,
            later_cycles: complete.len() - opening_cycles,
            threshold: RETENTION_FLOOR,
            rows,
        })
    }

    pub fn affected(&self) -> &[DipSeries] {
        &self.rows[..self.rows.partition_point(|r| r.below > 0)]
    }
}

/// Inputs are already sorted and unique. A missing opening value withholds
/// the comparison instead of moving the reference window forward.
pub(super) fn screen(
    key: &str,
    complete: &[u32],
    points: &[Point],
    direction: Direction,
    degraded: &[u32],
    scratch: &mut Vec<f64>,
) -> Option<DipSeries> {
    if complete.len() < MIN_CYCLES_FOR_DIPS {
        return None;
    }
    let width = retention_window_width(complete.len());
    scratch.clear();
    let mut points = points.iter().peekable();
    let mut includes_degraded = false;
    let mut value_at = |cycle: u32| {
        let index = cycle as usize;
        while points.next_if(|p| p.0 < index).is_some() {}
        let &(_, value) = points.next_if(|p| p.0 == index)?;
        includes_degraded |= degraded.binary_search(&cycle).is_ok();
        Some(value)
    };
    for &cycle in &complete[..width] {
        scratch.push(value_at(cycle)?);
    }
    let opening_median = median_in_place(scratch)?;
    let mut longest: Option<CycleRange> = None;
    let mut current: Option<CycleRange> = None;
    let mut worst = None;
    let mut checked = 0;
    let mut below = 0;
    for &cycle in &complete[width..] {
        let Some(value) = value_at(cycle) else {
            current = None;
            continue;
        };
        let ratio = performance_ratio(opening_median, value, direction)?;
        checked += 1;
        if worst.is_none_or(|(_, low)| ratio < low) {
            worst = Some((cycle, ratio));
        }
        if ratio >= RETENTION_FLOOR {
            current = None;
            continue;
        }
        below += 1;
        let first = current
            .filter(|r| r.last.checked_add(1) == Some(cycle))
            .map_or(cycle, |r| r.first);
        current = Some(CycleRange { first, last: cycle });
        if longest.is_none_or(|r| cycle - first > r.last - r.first) {
            longest = current;
        }
    }
    let (worst_cycle, worst_ratio) = worst?;
    Some(DipSeries {
        key: key.to_owned(),
        opening_median,
        checked,
        below,
        longest,
        worst_cycle,
        worst_ratio,
        includes_degraded,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use Direction::{HigherIsBetter as High, LowerIsBetter as Low};

    fn compare(values: &[f64], direction: Direction) -> Option<DipSeries> {
        let points: Vec<_> = values.iter().copied().enumerate().collect();
        screen(
            "test",
            &(0..values.len() as u32).collect::<Vec<_>>(),
            &points,
            direction,
            &[],
            &mut Vec::new(),
        )
    }

    #[test]
    fn exact_floor_is_included_in_coverage_but_never_marked_low() {
        assert!(compare(&[1.0; 8], High).is_none());
        let data = [99., 120., 100., 95., 94., 96., 94., 94., 101.];
        let row = compare(&data, High).unwrap();
        assert_eq!((row.opening_median, row.checked, row.below), (100., 6, 3));
        assert_eq!(row.longest, Some(CycleRange { first: 6, last: 7 }));
        assert_eq!((row.worst_cycle, row.worst_ratio), (4, 0.94));
        assert_eq!(row.low_percent(), "94.00%");
        assert_eq!(
            DipSeries {
                worst_ratio: 0.949999,
                ..row.clone()
            }
            .low_percent(),
            "<95.00%"
        );
        assert_eq!(
            DipSeries {
                worst_ratio: 0.00001,
                ..row
            }
            .low_percent(),
            "<0.01%"
        );
        let flat = compare(&[7.; 9], High).unwrap();
        assert_eq!((flat.checked, flat.below, flat.longest), (6, 0, None));
        assert_eq!(flat.worst_cycle, 3);
        let latency = compare(&[19., 19., 19., 20., 38., 19., 19., 19., 19.], Low).unwrap();
        assert_eq!(
            (latency.below, latency.worst_cycle, latency.worst_ratio),
            (1, 4, 0.5)
        );
    }

    #[test]
    fn no_interpolation_through_partial_cycles_or_missing_metrics() {
        let complete = [0, 2, 3, 4, 5, 7, 8, 9, 10, 11];
        let values = [
            (0, 10.),
            (1, 1.),
            (2, 30.),
            (3, 20.),
            (4, 1.),
            (5, 5.),
            (6, 0.1),
            (7, 1.),
            (8, 5.),
            (10, 8.),
            (11, 9.),
        ];
        let read = |points: &[Point], degraded| {
            screen("x", &complete, points, High, degraded, &mut Vec::new())
        };
        let row = read(&values, &[1, 6, 9]).unwrap();
        assert_eq!((row.opening_median, row.checked, row.below), (20., 6, 6));
        assert_eq!(row.longest, Some(CycleRange { first: 4, last: 5 }));
        assert_eq!(row.worst_cycle, 4);
        assert!(!row.includes_degraded);
        assert!(read(&values, &[2]).unwrap().includes_degraded);
        assert!(read(&values, &[11]).unwrap().includes_degraded);
        assert!(read(&values[1..], &[]).is_none());
        assert!(read(&values[..4], &[]).is_none());
    }

    #[test]
    fn sparse_coordinates_stay_bounded_and_unrepresentable_ratios_are_withheld() {
        let complete = [0, 1, 2, 3, 4, 5, 6, u32::MAX - 1, u32::MAX];
        let data: Vec<_> = complete
            .iter()
            .map(|&i| (i as usize, if i < 7 { 3. } else { 2. }))
            .collect();
        let row = screen("x", &complete, &data, High, &[], &mut Vec::new()).unwrap();
        assert_eq!(
            row.longest,
            Some(CycleRange {
                first: u32::MAX - 1,
                last: u32::MAX
            })
        );
        for dir in [High, Low] {
            let mut values = [f64::MAX; 9];
            values[6] = f64::MIN_POSITIVE;
            assert!(compare(&values, dir).is_none());
        }
    }

    #[test]
    fn every_pattern_of_six_drops_and_gaps_matches_independent_enumeration() {
        let complete: Vec<u32> = (0..9).collect();
        for mut mask in 0..3u32.pow(6) {
            let mut points = vec![(0, 1.), (1, 1.), (2, 1.)];
            let mut present = 0;
            let mut low = Vec::new();
            for i in 3..9 {
                match mask % 3 {
                    0 => {}
                    1 => {
                        points.push((i, 1.));
                        present += 1;
                    }
                    _ => {
                        points.push((i, 0.9));
                        present += 1;
                        low.push(i as u32);
                    }
                }
                mask /= 3;
            }
            let result = screen("m", &complete, &points, High, &[], &mut Vec::new());
            if present == 0 {
                assert!(result.is_none());
                continue;
            }
            let row = result.unwrap();
            let expected = (1..=6).rev().find_map(|n| {
                low.windows(n)
                    .find(|w| w[n - 1] - w[0] == (n - 1) as u32)
                    .map(|w| CycleRange {
                        first: w[0],
                        last: w[n - 1],
                    })
            });
            assert_eq!(
                (row.checked, row.below, row.longest),
                (present, low.len(), expected)
            );
        }
    }
}
