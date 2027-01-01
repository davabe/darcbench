//! Formatting of raw measurements in the terminal and offline reports.

/// Exact binary units, preserving differences of one byte at a threshold.
pub fn bytes(n: u64) -> String {
    if n > 0 && n.is_multiple_of(1 << 20) {
        format!("{} MiB", n >> 20)
    } else if n > 0 && n.is_multiple_of(1024) {
        format!("{} KiB", n >> 10)
    } else {
        format!("{n} B")
    }
}

/// Compact for the terminal. The share is a sizing model, never an
/// observation of actual worker placement or cache residency.
pub fn cache_probe(probe: u64, share: Option<u64>) -> String {
    let size = bytes(probe);
    let Some(share) = share else {
        return format!("{size}/worker, L2 share unknown");
    };
    let relation = match probe.cmp(&share) {
        std::cmp::Ordering::Less => "below",
        std::cmp::Ordering::Equal => "equals",
        std::cmp::Ordering::Greater => "above",
    };
    format!(
        "{size}/worker, {relation} modeled L2 share ({})",
        bytes(share)
    )
}

/// A phase can have just one microsecond of work across thousands of
/// transactions. Preserve the distinction between a tiny mean and zero.
pub fn milliseconds(ms: f64) -> String {
    if ms > 0.0 && ms < 0.001 {
        "<0.001".into()
    } else {
        format!("{ms:.3}")
    }
}

/// Distinguish a small positive contribution from zero and a nearly
/// complete share from all of the measured time.
pub fn time_share(share: f64) -> String {
    if share > 0.0 && share < 0.0001 {
        "<0.01%".into()
    } else if share > 0.9999 && share < 1.0 {
        ">99.99%".into()
    } else {
        format!("{:.2}%", 100.0 * share)
    }
}

/// Keep the same scale across a short row, such as a median with its bounds
/// or two measurements in a comparison. Add digits only when rounding would
/// make distinct values look identical. This conveys recorded differences
/// without inferring statistical significance.
pub fn format_row<const N: usize>(values: [f64; N]) -> [String; N] {
    let (scientific, mut digits) = precision(&values);
    loop {
        let text = values.map(|value| format_value(value, scientific, digits));
        // At most 17 significant digits identify any finite f64. The
        // smallest fixed-point magnitude begins at the third decimal.
        if digits >= 19
            || !(0..N).any(|i| {
                (0..i)
                    .any(|j| values[i].is_finite() && values[i] != values[j] && text[i] == text[j])
            })
        {
            return text;
        }
        digits += 1;
    }
}

/// Format a variable-length series at a shared precision. Test adjacent
/// values in sorted order so a large series needs no pairwise scan.
pub fn format_series(values: &[f64]) -> Vec<String> {
    let mut order: Vec<_> = (0..values.len())
        .filter(|&i| values[i].is_finite())
        .collect();
    order.sort_unstable_by(|&a, &b| values[a].total_cmp(&values[b]));
    let (scientific, mut digits) = precision(values);
    loop {
        let text = values
            .iter()
            .map(|&v| format_value(v, scientific, digits))
            .collect::<Vec<_>>();
        if digits >= 19
            || !order.windows(2).any(|pair| {
                let (i, j) = (pair[0], pair[1]);
                values[i] != values[j] && text[i] == text[j]
            })
        {
            return text;
        }
        digits += 1;
    }
}

fn precision(values: &[f64]) -> (bool, usize) {
    let mut magnitudes = values
        .iter()
        .copied()
        .map(f64::abs)
        .filter(|v| v.is_finite());
    let smallest = magnitudes
        .clone()
        .filter(|x| *x > 0.0)
        .reduce(f64::min)
        .unwrap_or(0.0);
    let scientific = (smallest != 0.0 && smallest < 0.001) || magnitudes.any(|x| x >= 1e7);
    let digits = if scientific {
        3
    } else if smallest >= 100_000.0 {
        0
    } else if smallest >= 1000.0 {
        1
    } else if smallest >= 10.0 {
        2
    } else if smallest >= 1.0 {
        3
    } else if smallest >= 0.1 || smallest == 0.0 {
        4
    } else if smallest >= 0.01 {
        5
    } else {
        6
    };
    (scientific, digits)
}

fn format_value(value: f64, scientific: bool, digits: usize) -> String {
    if !value.is_finite() {
        "n/a".into()
    } else if scientific {
        format!("{value:.digits$e}")
    } else {
        format!("{value:.digits$}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_and_unsorted_series_preserve_row_precision() {
        for v in [0.00004_f64, 0.001, 1.0, 199.0, 99_999.0, 1.1e11] {
            let values = [v.next_up(), v, 0.0, v, v.next_down(), f64::NAN];
            let text = format_series(&values);
            assert_eq!(text, format_row(values));
            assert_eq!(text[1], text[3]);
            assert_ne!(text[0], text[1]);
            assert_ne!(text[1], text[4]);
        }
        assert!(format_series(&[]).is_empty());
    }

    #[test]
    fn latency_and_exact_zero_never_share_a_label() {
        assert_eq!(
            format_row([0.0004, 0.0002, 0.0]),
            ["4.000e-4", "2.000e-4", "0.000e0"]
        );
        assert_eq!(
            format_row([1.0, 1.00001, 1.00001]),
            ["1.00000", "1.00001", "1.00001"]
        );
        assert_eq!(format_row([f64::NAN, f64::INFINITY]), ["n/a", "n/a"]);
    }

    #[test]
    fn distinct_neighbors_remain_ordered_at_each_change_of_scale() {
        for v in [
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            0.001,
            0.01,
            0.1,
            1.0,
            10.0,
            1000.0,
            100_000.0,
            1e7,
            1e308,
        ] {
            let [a, b, c] = format_row([v.next_down(), v, v.next_up()])
                .map(|s| s.parse::<f64>().unwrap_or(f64::NAN));
            assert!(a < b && b < c, "{v:e}");
        }
    }
}
