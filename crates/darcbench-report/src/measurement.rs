//! Formatting of raw measurements in the terminal and offline reports.

/// Keep the same scale across a short row, such as a median with its bounds
/// or two measurements in a comparison. Add digits only when rounding would
/// make distinct values look identical. This conveys recorded differences
/// without inferring statistical significance.
pub fn format_row<const N: usize>(values: [f64; N]) -> [String; N] {
    let magnitudes = values.map(f64::abs);
    let smallest = magnitudes
        .iter()
        .copied()
        .filter(|x| x.is_finite() && *x > 0.0)
        .reduce(f64::min)
        .unwrap_or(0.0);
    let scientific = (smallest != 0.0 && smallest < 0.001)
        || magnitudes.iter().any(|x| x.is_finite() && *x >= 1e7);
    let mut digits = if scientific {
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
    loop {
        let text = values.map(|value| {
            if !value.is_finite() {
                "n/a".into()
            } else if scientific {
                format!("{value:.digits$e}")
            } else {
                format!("{value:.digits$}")
            }
        });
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

#[cfg(test)]
mod tests {
    use super::*;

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
