//! PostgreSQL 17 non-aggregated, single-script transaction logs.
//! Latency starts at the scheduled instant and therefore includes lag.

use super::{counter, BenchResult, EXEC_TIMEOUT, LATENCY_CLIENTS};

/// A Poisson schedule does not prescribe an exact transaction count.
/// Allow more than twice the expected 4,000. Reject an overrun instead of
/// computing a percentile of the retained prefix.
const MAX_ROWS: usize = 8192;
const CLIENTS: usize = LATENCY_CLIENTS as usize;
const MAX_US: u64 = EXEC_TIMEOUT.as_secs() * 1_000_000;
pub(super) const SAMPLING: &str = "pgbench17_scheduled_us_nearest_rank_v1";

#[derive(serde::Serialize)]
pub(super) struct Trace {
    complete: bool,
    /// Client ID, transaction number, scheduled latency and lag. Epoch
    /// coordinates are checked while parsing and left out of the report.
    rows: Vec<[u64; 4]>,
}

fn row(line: &str) -> Option<[u64; 4]> {
    let mut fields = line.split_ascii_whitespace();
    let mut number = || counter(fields.next()?);
    let client = number()?;
    let sequence = number()?;
    let us = number()?;
    let script = number()?;
    let seconds = number()?;
    let micros = number()?;
    let lag = number()?;
    (fields.next().is_none() && script == 0 && seconds > 0 && micros < 1_000_000)
        .then_some([client, sequence, us, lag])
}

impl Trace {
    pub(super) fn parse(text: &str, succeeded: bool) -> Self {
        let mut complete = succeeded && text.ends_with('\n');
        let mut rows = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if i >= MAX_ROWS {
                complete = false;
                break;
            }
            if let Some(values) = row(line) {
                rows.push(values);
            } else {
                complete = false;
            }
        }
        Self { complete, rows }
    }

    /// Reconcile the entire trace with the independent, three-decimal
    /// millisecond summary before admitting any latency from this phase.
    pub(super) fn percentiles(&self, summary: &BenchResult) -> Option<[Option<f64>; 3]> {
        if !self.complete || self.rows.len() as u64 != summary.transactions {
            return None;
        }
        let mut counts = [0_u64; CLIENTS];
        let (mut sum, mut squared, mut lag_sum, mut lag_max) = (0_u128, 0_u128, 0_u64, 0_u64);
        let mut times = Vec::with_capacity(self.rows.len());
        for &[client, sequence, us, lag] in &self.rows {
            let count = counts.get_mut(usize::try_from(client).ok()?)?;
            *count += 1;
            if sequence != *count || !(1..=MAX_US).contains(&us) || lag > us {
                return None;
            }
            times.push(us);
            sum += u128::from(us);
            squared += u128::from(us).pow(2);
            lag_sum += lag;
            lag_max = lag_max.max(lag);
        }
        if counts.contains(&0) {
            return None;
        }
        let n = times.len();
        // Delay floating point arithmetic until after subtracting the
        // integer moments. Both terms are bounded by (8192 × 300e6)^2.
        let deviation = ((squared * n as u128 - sum * sum) as f64).sqrt() / n as f64;
        let agrees = |ms: f64, us: f64| (ms * 1000.0 - us).abs() <= 0.501;
        if !agrees(summary.latency_mean_ms, sum as f64 / n as f64)
            || !agrees(summary.latency_stddev_ms?, deviation)
            || !agrees(summary.schedule_lag_ms?, lag_sum as f64 / n as f64)
            || !agrees(summary.max_lag_ms?, lag_max as f64)
        {
            return None;
        }
        times.sort_unstable();
        Some([50, 95, 99].map(|p| {
            // Require one expected observation in the complementary tail.
            (n * (100 - p) >= 100).then(|| times[(n * p).div_ceil(100) - 1] as f64 / 1000.0)
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn fixture(n: usize) -> (String, BenchResult) {
        let lines = (0..n)
            .map(|i| {
                format!(
                    "{} {} {} 0 1234567890 2345 2\n",
                    i % 4,
                    1 + i / 4,
                    (i + 1) * 1000
                )
            })
            .collect();
        (
            lines,
            BenchResult {
                transactions: n as u64,
                latency_mean_ms: (n + 1) as f64 / 2.0,
                latency_stddev_ms: Some((((n * n - 1) as f64) / 12.0).sqrt()),
                schedule_lag_ms: Some(0.002),
                max_lag_ms: Some(0.002),
                ..Default::default()
            },
        )
    }

    #[test]
    fn nearest_ranks_count_every_client_and_keep_the_scheduled_lag() {
        for (n, expected) in [
            (19, [Some(10.0), None, None]),
            (20, [Some(10.0), Some(19.0), None]),
            (99, [Some(50.0), Some(95.0), None]),
            (100, [Some(50.0), Some(95.0), Some(99.0)]),
            (101, [Some(51.0), Some(96.0), Some(100.0)]),
        ] {
            let (text, summary) = fixture(n);
            assert_eq!(
                Trace::parse(&text, true).percentiles(&summary),
                Some(expected)
            );
        }
    }

    #[test]
    fn partial_logs_bad_counters_and_inconsistent_moments_never_earn_a_tail() {
        let (text, mut summary) = fixture(100);
        for bad in [
            "0 1 failed 0 1234567890 2345 2",
            "0 1 1000 1 1234567890 2345 2",
            "0 1 1000 0 1234567890 1000000 2",
            "0 1 1000 0 1234567890 2345 2000",
            "0 1 1000 0 1234567890 2345 2 extra",
            "0 2 1000 0 1234567890 2345 2",
            "4 1 1000 0 1234567890 2345 2",
            "0 1 18446744073709551615 0 1234567890 2345 2",
        ] {
            let changed = text.replacen(text.lines().next().unwrap(), bad, 1);
            assert_eq!(
                Trace::parse(&changed, true).percentiles(&summary),
                None,
                "{bad}"
            );
        }
        let trace = Trace::parse(&text, true);
        assert_eq!(Trace::parse(&text, false).percentiles(&summary), None);
        assert_eq!(
            Trace::parse(text.trim_end(), true).percentiles(&summary),
            None
        );
        summary.transactions -= 1;
        assert_eq!(trace.percentiles(&summary), None);
        summary.transactions += 1;
        summary.latency_mean_ms += 0.001;
        assert_eq!(trace.percentiles(&summary), None);
        summary.latency_mean_ms -= 0.001;
        summary.latency_stddev_ms = None;
        assert_eq!(trace.percentiles(&summary), None);
        let (text, summary) = fixture(MAX_ROWS + 1);
        let trace = Trace::parse(&text, true);
        assert_eq!(trace.rows.len(), MAX_ROWS);
        assert!(!trace.complete);
        assert_eq!(trace.percentiles(&summary), None);
    }
}
