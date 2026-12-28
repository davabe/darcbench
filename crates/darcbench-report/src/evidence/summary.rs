//! Necessary conditions for multi-observation summaries without raw data.
//! These checks cannot recover lost samples or certify a distribution.

use darcbench_protocol::{stats::summary_matches_samples, Metric};

/// The caller has checked finite, nonnegative observations and dispersion,
/// ordered extrema, the headline median and the workload's right to omit data.
pub(super) fn plausible(metric: &Metric) -> bool {
    let s = &metric.summary;
    debug_assert!(s.n > 1);
    if !metric.outliers.is_empty()
        && (s.n < 4
            || metric.outliers.iter().any(|&index| index >= s.n)
            || metric.outliers.windows(2).any(|p| p[0] >= p[1])
            || s.mad.is_some_and(|mad| mad <= f64::EPSILON))
    {
        return false;
    }
    // The ordered observations are determined exactly in these two cases.
    match s.n {
        2 => return summary_matches_samples(s, &[s.min, s.max]),
        3 => return summary_matches_samples(s, &[s.min, s.median, s.max]),
        _ => {}
    }
    let expected_cv = if s.mean > f64::EPSILON {
        Some(s.stddev / s.mean)
    } else {
        None
    };
    if s.cv != expected_cv
        || s.mad
            .is_some_and(|mad| !(0.0..=(s.max - s.median).max(s.median - s.min)).contains(&mad))
    {
        return false;
    }
    // Both generations of the interval use two observed order statistics.
    match s.ci95 {
        Some((lo, hi))
            if s.n >= 6 && (s.min..=s.median).contains(&lo) && (s.median..=s.max).contains(&hi) => {
        }
        None if s.n < 6 => {}
        _ => return false,
    }

    let n = s.n as f64;
    let range = s.max - s.min;
    // At least one observation attains each extreme. The least possible
    // sum above the minimum also includes floor(n/2) median offsets.
    // For even n the central pair contributes twice the median together.
    // Reverse the argument to bound the sum below the maximum.
    let weight = (s.n / 2) as f64 / n;
    let roundoff = s.max * (8.0 * n * f64::EPSILON).min(1.0) + 4.0 * f64::from_bits(1);
    if s.mean - s.min + roundoff < range / n + weight * (s.median - s.min)
        || s.max - s.mean + roundoff < range / n + weight * (s.max - s.median)
    {
        return false;
    }

    // The extremes alone contribute two squared deviations. Centering on
    // the midpoint instead of the mean bounds each deviation by range / 2.
    // Keep Bessel's correction. Allow for squared subnormal underflow.
    let denominator = (n - 1.0).sqrt();
    let lower = ((s.mean - s.min) / denominator).hypot((s.max - s.mean) / denominator);
    let upper = (range * 0.5) * (n / (n - 1.0)).sqrt();
    let tolerance = 2.0 * roundoff + 4.0 * f64::from_bits(1).sqrt();
    s.stddev + tolerance >= lower && s.stddev <= upper + tolerance
}
