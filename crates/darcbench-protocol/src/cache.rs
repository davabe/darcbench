//! Evidence reported by the pinned Valkey client.

use serde::{Deserialize, Serialize};

/// The client subtracts two integer millisecond timestamps per PING,
/// accumulates an integer total and prints its mean to two decimal places.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyProbe {
    pub min_ms: u64,
    pub max_ms: u64,
    pub mean_ms: f64,
    pub samples: u64,
}

impl LatencyProbe {
    /// Can any integer sample with both observed extrema produce this mean?
    /// Every integer sum in the interval below is attainable. Choose the
    /// nearest one to the printed centre, then reproduce the client rounding.
    /// This handles both short series with gaps and half-way values.
    pub fn is_credible(&self) -> bool {
        let n = self.samples;
        if n == 0
            || self.min_ms > self.max_ms
            || !self.mean_ms.is_finite()
            || !(self.min_ms as f64..=self.max_ms as f64).contains(&self.mean_ms)
        {
            return false;
        }
        // The timed probe cannot approach the exact-integer limit of f64.
        if n.checked_mul(self.max_ms).is_none_or(|x| x > 1 << 53) {
            return false;
        }
        let least = self.min_ms * (n - 1) + self.max_ms;
        let most = self.max_ms * (n - 1) + self.min_ms;
        if least > most {
            return false; // A single observation has identical extrema.
        }
        let sum = ((self.mean_ms * n as f64).round() as u64).clamp(least, most);
        let candidate = sum as f64 / n as f64;
        format!("{candidate:.2}").parse::<f64>() == Ok(self.mean_ms)
    }
}

/// Selected fields from a single INFO response. Zero denotes a command
/// that has not run since this disposable service was started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperationCounts {
    pub hits: u64,
    pub misses: u64,
    pub get: u64,
    pub set: u64,
    pub incr: u64,
    pub rejected: u64,
    pub failed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateWindow {
    /// Elapsed monotonic time around the client invocation.
    pub elapsed_ns: u64,
    pub reported_ops_per_second: Option<f64>,
    /// Server-side counters after the client exited.
    pub after: OperationCounts,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeWindow {
    pub elapsed_ns: u64,
    pub reported: Option<LatencyProbe>,
}

#[derive(Default, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CacheTrace {
    pub initial: Option<OperationCounts>,
    /// GET, pipelined GET, SET, INCR, in order. A failure can leave a prefix.
    pub phases: Vec<RateWindow>,
    pub probe: Option<ProbeWindow>,
}

/// Valkey 8.1.9 prints a single-precision rate computed from an integer
/// millisecond duration. Find the earliest matching tick without looping
/// over a possibly hostile duration. The two clock reads can straddle a
/// tick, so a sub-millisecond invocation can still yield a 1 ms duration.
pub fn rate_fits_clock(rate: f64, elapsed_ns: u64) -> bool {
    if !rate.is_finite() || rate <= 0.0 || elapsed_ns == 0 {
        return false;
    }
    let printed = |ms: u64| {
        let rps = 100_000.0f32 / (ms as f32 / 1_000.0);
        format!("{rps:.2}").parse::<f64>().unwrap_or(f64::NAN)
    };
    let mut first = 1;
    let mut last = elapsed_ns / 1_000_000 + 1;
    while first < last {
        let mid = first + (last - first) / 2;
        if printed(mid) > rate {
            first = mid + 1;
        } else {
            last = mid;
        }
    }
    printed(first) == rate
}

impl ProbeWindow {
    /// The client waits for more than five seconds and sleeps 10 ms
    /// between PINGs. Each integer difference can overstate the elapsed
    /// interval by at most one millisecond if the wall clock is stable.
    pub fn fits_clock(&self) -> bool {
        let Some(p) = self.reported else {
            return self.elapsed_ns > 0;
        };
        if !p.is_credible() || self.elapsed_ns < 5_000_000_000 {
            return false;
        }
        let wall_ms = self.elapsed_ns as f64 / 1e6;
        let count = p.samples as f64;
        let min_ping = ((p.mean_ms - 0.005).max(p.min_ms as f64) - 1.0).max(0.0) * count;
        let min_sum = min_ping.max(p.max_ms.saturating_sub(1) as f64);
        (count - 1.0) * 10.0 + min_sum <= wall_ms + 0.000001
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reproduce_csv_rounding_and_test_the_earliest_tick() {
        for (rate, ms) in [
            (100_000.0, 1000),
            (2301.23, 43_455),
            (13892.75, 7198),
            (2379.54, 42_025),
            (2489.98, 40_161),
        ] {
            assert!(rate_fits_clock(rate, ms * 1_000_000));
            assert!(rate_fits_clock(rate, ms * 1_000_000 - 1));
            assert!(!rate_fits_clock(rate, (ms - 2) * 1_000_000));
        }
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, 100_000.01] {
            assert!(!rate_fits_clock(invalid, u64::MAX));
        }
        assert!(rate_fits_clock(555.56, 180_000_000_000));
        assert!(!rate_fits_clock(10.0, 180_000_000_000));
    }

    #[test]
    fn the_probe_fits_inside_the_measured_interval() {
        let mut window = ProbeWindow {
            elapsed_ns: 5_000_000_000,
            reported: Some(LatencyProbe {
                samples: 471,
                min_ms: 0,
                max_ms: 2,
                mean_ms: 0.23,
            }),
        };
        assert!(window.fits_clock());
        window.elapsed_ns -= 1;
        assert!(!window.fits_clock());
        window.elapsed_ns += 1;
        window.reported = Some(LatencyProbe {
            samples: 502,
            ..LatencyProbe::default()
        });
        assert!(!window.fits_clock());
        window.reported = Some(LatencyProbe {
            samples: 471,
            min_ms: 1,
            max_ms: 3,
            mean_ms: 2.0,
        });
        assert!(!window.fits_clock());
    }

    #[test]
    fn check_small_rounded_summaries_against_all_integer_sums() {
        for n in 1..=16 {
            for min in 0..=3 {
                for max in min..=4 {
                    let possible: std::collections::BTreeSet<_> = ((n - 1) * min + max
                        ..=(n - 1) * max + min)
                        .map(|total| format!("{:.2}", total as f64 / n as f64))
                        .collect();
                    for hundredths in min * 100..=max * 100 {
                        let mean = hundredths as f64 / 100.0;
                        let probe = LatencyProbe {
                            samples: n,
                            min_ms: min,
                            max_ms: max,
                            mean_ms: mean,
                        };
                        assert_eq!(
                            probe.is_credible(),
                            possible.contains(&format!("{mean:.2}")),
                            "{probe:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn hostile_limits_do_not_overflow() {
        for (max_ms, samples) in [(0, 0), (u64::MAX, 1), (2, u64::MAX), (1, u64::MAX)] {
            let probe = LatencyProbe {
                samples,
                min_ms: 0,
                max_ms,
                mean_ms: 0.0,
            };
            assert!(!probe.is_credible());
        }
    }
}
