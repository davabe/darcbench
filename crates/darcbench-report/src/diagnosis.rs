//! Observations accompanying a change in sustained performance.
//!
//! Co-occurring trends do not identify the cause of a slowdown. A governor
//! transition, a change in instruction mix or power management can all change
//! reported frequency. Steal alone cannot establish another tenant's actions
//! or a provider credit balance. Preserve the original enum for signed files
//! and emit independent descriptive signals for new runs.

use darcbench_inventory::TelemetrySnapshot;
use serde::{Deserialize, Serialize};

// Exploratory display thresholds. They never alter scores or remove samples.
const STEAL_RISE_PP: f64 = 5.0;
const STEAL_HIGH_PCT: f64 = 5.0;
const FREQUENCY_DROP: f64 = 0.05;
const STEAL_VOLATILITY_PP: f64 = 3.0;
const TEMP_RISE_C: f64 = 5.0;

/// Original v1 diagnosis vocabulary. The three specific causal labels are
/// retained solely for reading existing results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SustainedCause {
    Sustained,
    ThermalThrottling,
    BurstCreditExhaustion,
    NoisyNeighbour,
    Undiagnosed,
}

impl SustainedCause {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sustained => "No aggregate decline flagged in the compared cycles",
            Self::ThermalThrottling => "Thermal or power throttling (legacy hypothesis)",
            Self::BurstCreditExhaustion => "Burst credits exhausted (legacy hypothesis)",
            Self::NoisyNeighbour => "Noisy neighbour (legacy hypothesis)",
            Self::Undiagnosed => "Cause of decline undetermined",
        }
    }
}

/// Independent observations, which can coexist during the same run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SustainedSignal {
    FrequencyFell,
    TemperatureRose,
    StealRose,
    StealVariable,
    StealHigh,
    CgroupThrottled,
}
/// The telemetry evidence a diagnosis rests on, published so it can be argued
/// with.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SustainedEvidence {
    /// Mean steal time over the opening window, in per cent. A zero may
    /// be a missing-value placeholder when the windows are unavailable.
    pub steal_pct_opening: f64,
    /// Mean steal time over the closing window, with the same convention.
    pub steal_pct_closing: f64,
    /// Standard deviation of steal across the whole run, in percentage points.
    pub steal_pct_stddev: f64,
    /// Fractional fall in mean clock between the endpoint windows.
    /// `None` when either window lacks adequate readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_drop: Option<f64>,
    /// Rise in mean temperature between the windows, in degrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature_rise_c: Option<f64>,
    /// Telemetry samples the windows were taken from.
    pub samples: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steal_windows_available: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<SustainedSignal>,
}
/// Descriptive evidence accompanying the recorded aggregate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SustainedDiagnosis {
    pub cause: SustainedCause,
    /// Window coverage, observations and interpretation limits.
    pub explanation: String,
    pub evidence: SustainedEvidence,
}

/// Only the inputs used after the set of complete cycles is known.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DiagnosisTick {
    frequency: Option<f64>,
    temperature: Option<f64>,
    steal: Option<f64>,
    span: u32,
    throttled: bool,
}

/// The verifier already holds the full snapshots for counter checks. Use
/// the same window calculations without allocating a second series there.
pub(crate) trait Observation {
    fn diagnosis_tick(&self) -> DiagnosisTick;
}

impl Observation for TelemetrySnapshot {
    fn diagnosis_tick(&self) -> DiagnosisTick {
        DiagnosisTick {
            frequency: self.cpu_freq_mhz.filter(|v| *v > 0.0),
            temperature: self.cpu_temp_c.filter(|v| *v > 0.0 && *v <= 150.0),
            steal: (!self.cpu_unavailable && (0.0..=100.0).contains(&self.cpu_steal_pct))
                .then_some(self.cpu_steal_pct),
            span: self.cpu_interval_ticks.unwrap_or(1).max(1),
            throttled: self.cgroup_cpu.is_some_and(|delta| {
                delta.elapsed_usec > 0
                    && (delta.throttled_periods.is_some_and(|n| n > 0)
                        || delta.throttled_usec.is_some_and(|n| n > 0))
            }),
        }
    }
}

impl Observation for DiagnosisTick {
    fn diagnosis_tick(&self) -> DiagnosisTick {
        *self
    }
}

/// One slice per required cycle, including empty slices when a cycle was
/// too short to be sampled. The compatibility API uses one slice per third.
struct Window<'a, T> {
    slices: Vec<&'a [T]>,
    by_cycle: bool,
}

impl<T: Observation> Window<'_, T> {
    fn mean(&self, interval: bool, project: impl Fn(DiagnosisTick) -> Option<f64>) -> Option<f64> {
        let mut total = 0.0;
        let mut n = 0usize;
        for slice in &self.slices {
            let before = n;
            // Recovered counters can include more than one tick. Keep
            // every interval whose start lies in the selected cycle.
            // Older records use the original one-tick convention.
            for value in slice
                .iter()
                .map(Observation::diagnosis_tick)
                .enumerate()
                .filter(|(i, tick)| !self.by_cycle || !interval || *i >= tick.span as usize)
                .filter_map(|(_, tick)| project(tick))
                .filter(|v| v.is_finite())
            {
                total += value;
                n += 1;
            }
            if before == n {
                // A metric cannot silently compare only a subset of a window.
                return None;
            }
        }
        if n >= 2 && total.is_finite() {
            Some(total / n as f64)
        } else {
            None
        }
    }
}

fn steal_stddev(samples: &[impl Observation]) -> Option<f64> {
    let values = samples.iter().filter_map(|s| s.diagnosis_tick().steal);
    // Preserve the two passes and their summation order without collecting
    // another vector of observations at finalisation.
    let mut n = 0usize;
    let total = values.clone().inspect(|_| n += 1).sum::<f64>();
    if n < 2 {
        return None;
    }
    let mean = total / n as f64;
    let variance = values.map(|v| (v - mean).powi(2)).sum::<f64>() / (n as f64 - 1.0);
    Some(variance.sqrt())
}

/// Compare the endpoint windows, keeping whole-run signals independent.
fn gather<T: Observation>(
    samples: &[T],
    opening: &Window<'_, T>,
    closing: &Window<'_, T>,
) -> SustainedEvidence {
    let freq = |s: DiagnosisTick| s.frequency;
    let temp = |s: DiagnosisTick| s.temperature;
    let frequency_drop = opening
        .mean(false, freq)
        .zip(closing.mean(false, freq))
        .map(|(first, last)| 1.0 - last / first)
        .filter(|drop| drop.is_finite());
    let temperature_rise_c = opening
        .mean(false, temp)
        .zip(closing.mean(false, temp))
        .map(|(first, last)| last - first);

    let steal = |s: DiagnosisTick| s.steal;
    let initial = opening.mean(true, steal);
    let final_steal = closing.mean(true, steal);
    let variation = steal_stddev(samples);
    let mut signals = Vec::new();
    if frequency_drop.is_some_and(|drop| drop >= FREQUENCY_DROP) {
        signals.push(SustainedSignal::FrequencyFell);
    }
    if temperature_rise_c.is_some_and(|rise| rise >= TEMP_RISE_C) {
        signals.push(SustainedSignal::TemperatureRose);
    }
    if initial
        .zip(final_steal)
        .is_some_and(|(first, last)| last - first >= STEAL_RISE_PP)
    {
        signals.push(SustainedSignal::StealRose);
    }
    if variation.is_some_and(|sd| sd >= STEAL_VOLATILITY_PP) {
        signals.push(SustainedSignal::StealVariable);
    }
    if final_steal.is_some_and(|last| last >= STEAL_HIGH_PCT) {
        signals.push(SustainedSignal::StealHigh);
    }
    if samples.iter().any(|s| s.diagnosis_tick().throttled) {
        signals.push(SustainedSignal::CgroupThrottled);
    }
    SustainedEvidence {
        steal_pct_opening: initial.unwrap_or(0.0),
        steal_pct_closing: final_steal.unwrap_or(0.0),
        steal_pct_stddev: variation.unwrap_or(0.0),
        frequency_drop,
        temperature_rise_c,
        samples: samples.len(),
        steal_windows_available: Some(initial.is_some() && final_steal.is_some()),
        signals,
    }
}
/// Legacy call without cycle coordinates. Only telemetry thirds are known.
pub fn diagnose(
    retention: Option<f64>,
    declined: bool,
    samples: &[TelemetrySnapshot],
) -> Option<SustainedDiagnosis> {
    let retention = retention?;
    let width = (samples.len() / 3).max(1).min(samples.len());
    let by_ticks = |slice| Window {
        slices: vec![slice],
        by_cycle: false,
    };
    let evidence = gather(
        samples,
        &by_ticks(&samples[..width]),
        &by_ticks(&samples[samples.len() - width..]),
    );
    explain(retention, declined, evidence,
        "Telemetry compares the first and last thirds of recorded ticks. These can include partial cycles and differ from the cycles used for retention.")
}

/// Align telemetry comparisons to the same complete cycles as retention.
/// Each range indexes the recorded samples before and after running that
/// cycle. Missing, overlapping or invalid ranges never imply a cool or idle CPU.
pub fn diagnose_cycles(
    sustained: Option<&darcbench_scoring::SustainedOutcome>,
    modules: &[darcbench_protocol::ModuleResult],
    samples: &[TelemetrySnapshot],
    cycle_ranges: &[crate::bundle::CycleWindow],
) -> Option<SustainedDiagnosis> {
    diagnose_series(sustained, modules, samples, cycle_ranges)
}

pub(crate) fn diagnose_series<T: Observation>(
    sustained: Option<&darcbench_scoring::SustainedOutcome>,
    modules: &[darcbench_protocol::ModuleResult],
    samples: &[T],
    cycle_ranges: &[crate::bundle::CycleWindow],
) -> Option<SustainedDiagnosis> {
    use darcbench_scoring::sustained::{
        complete_cycles, retention_window_width, MIN_CYCLES_FOR_RETENTION,
    };

    let sustained = sustained?;
    let cycles = complete_cycles(modules);
    let valid = cycles.len() >= MIN_CYCLES_FOR_RETENTION
        && cycles.len() == sustained.cycles
        && cycles.last() == Some(&sustained.scored_cycle)
        && cycle_ranges
            .iter()
            .all(|range| range.start <= range.end && range.end <= samples.len())
        && cycle_ranges
            .windows(2)
            .all(|w| w[0].cycle < w[1].cycle && w[0].end <= w[1].start);
    let window = |indices: &[u32]| Window {
        slices: indices
            .iter()
            .map(|index| {
                cycle_ranges
                    .binary_search_by_key(index, |range| range.cycle)
                    .ok()
                    .and_then(|i| samples.get(cycle_ranges[i].start..cycle_ranges[i].end))
                    .unwrap_or_default()
            })
            .collect(),
        by_cycle: true,
    };
    let (opening, closing, mut description) = if valid {
        let width = retention_window_width(cycles.len());
        let left = &cycles[..width];
        let right = &cycles[cycles.len() - width..];
        let describe = |indices: &[u32]| {
            if indices.len() == 1 {
                indices[0].to_string()
            } else {
                format!(
                    "{} through {} ({} complete)",
                    indices[0],
                    indices[indices.len() - 1],
                    indices.len()
                )
            }
        };
        let opening = window(left);
        let closing = window(right);
        let ticks = |w: &Window<'_, T>| w.slices.iter().map(|slice| slice.len()).sum::<usize>();
        let mut text = format!(
            "Telemetry windows use complete cycles {} and {} (zero-based), with {} and {} recorded ticks respectively. The first CPU interval in each cycle is excluded from steal means.",
            describe(left), describe(right), ticks(&opening), ticks(&closing)
        );
        if opening
            .slices
            .iter()
            .chain(&closing.slices)
            .any(|s| s.is_empty())
        {
            text.push_str(
                " At least one required cycle lacks telemetry, so endpoint trends are unavailable.",
            );
        }
        (opening, closing, text)
    } else {
        (
            window(&[]),
            window(&[]),
            "Missing or inconsistent cycle coordinates prevent a telemetry trend comparison."
                .into(),
        )
    };
    if modules.iter().any(|m| m.cycle > sustained.scored_cycle)
        || cycle_ranges
            .iter()
            .any(|range| range.cycle > sustained.scored_cycle)
    {
        description.push_str(" Later partial cycles fall outside the retention comparison.");
    }
    description.push_str(" Steal variability and cgroup observations cover the full recorded run.");
    let evidence = gather(samples, &opening, &closing);
    explain(
        sustained.retention,
        sustained.declined(),
        evidence,
        &description,
    )
}

fn explain(
    retention: f64,
    declined: bool,
    evidence: SustainedEvidence,
    coordinates: &str,
) -> Option<SustainedDiagnosis> {
    if !retention.is_finite() || retention <= 0.0 {
        return None;
    }
    let cause = if declined {
        SustainedCause::Undiagnosed
    } else {
        SustainedCause::Sustained
    };
    let mut explanation = format!(
        "The geometric mean of per-metric retention was {:.1}%. Inspect individual metrics for losses masked by the aggregate. {coordinates}",
        retention * 100.0
    );
    for signal in &evidence.signals {
        explanation.push_str(match signal {
            SustainedSignal::FrequencyFell => " Reported CPU frequency fell. Check the workload mix, governor and power limits.",
            SustainedSignal::TemperatureRose => " The observed CPU temperature rose. Consult hardware throttle counters before attributing a loss to heat.",
            SustainedSignal::StealRose => " Steal rose. This does not establish a provider credit balance or identify a competing workload.",
            SustainedSignal::StealVariable => " Steal varied across observations.",
            SustainedSignal::StealHigh => " Mean steal in the closing window was elevated.",
            SustainedSignal::CgroupThrottled => " The kernel reported throttling in the sampled cgroup. The group may include other processes.",
        });
    }
    if declined {
        explanation.push_str(" These observations cannot establish the cause of a loss. Compare CPU, memory and disk retention separately.");
    }
    if evidence.steal_windows_available == Some(false) {
        explanation
            .push_str(" Too few valid CPU samples to compare steal time across both windows.");
        if evidence.signals.contains(&SustainedSignal::StealHigh) {
            explanation.push_str(&format!(
                " The closing window alone averaged {:.1}%.",
                evidence.steal_pct_closing
            ));
        }
    }
    Some(SustainedDiagnosis {
        cause,
        explanation,
        evidence,
    })
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    fn sample(steal: f64, freq: Option<f64>, temp: Option<f64>) -> TelemetrySnapshot {
        TelemetrySnapshot {
            cpu_busy_pct: 100.0,
            cpu_external_busy_pct: 0.0,
            cpu_steal_pct: steal,
            cpu_iowait_pct: 0.0,
            procfs: None,
            load1: 4.0,
            agent_rss_bytes: None,
            mem_used_bytes: 0,
            mem_total_bytes: 0,
            swap_used_bytes: 0,
            cpu_freq_mhz: freq,
            cpu_temp_c: temp,
            cpu_critical_margin_c: None,
            cpu_critical_margin_partial: false,
            cpu_core_coverage: None,
            psi_cpu_some_avg10: None,
            psi_io_some_avg10: None,
            psi_mem_some_avg10: None,
            cpu_unavailable: false,
            cpu_external_unavailable: false,
            cpu_interval_ticks: None,
            cpu_time: None,
            cgroup_cpu: None,
            disk_unavailable: false,
            net_unavailable: false,
            disk_read_bytes_per_s: 0,
            disk_write_bytes_per_s: 0,
            net_rx_bytes_per_s: 0,
            net_tx_bytes_per_s: 0,
        }
    }

    /// Half the samples at the opening condition, half at the closing one.
    fn series(open: TelemetrySnapshot, close: TelemetrySnapshot) -> Vec<TelemetrySnapshot> {
        let mut out = vec![open; 30];
        out.extend(std::iter::repeat_n(close, 30));
        out
    }

    #[test]
    fn a_run_that_did_not_cycle_is_not_diagnosed() {
        assert!(diagnose(None, false, &[]).is_none());
    }

    #[test]
    fn a_machine_that_held_up_is_told_so() {
        let samples = series(
            sample(0.0, Some(3800.0), Some(55.0)),
            sample(0.0, Some(3800.0), Some(56.0)),
        );
        let d = diagnose(Some(0.99), false, &samples).expect("diagnosis");
        assert_eq!(d.cause, SustainedCause::Sustained);
    }

    /// The bare-metal signature: the clock falls and the heat rises.
    #[test]
    fn a_falling_clock_and_temperature_rise_are_observations() {
        let samples = series(
            sample(0.0, Some(4000.0), Some(52.0)),
            sample(0.0, Some(2800.0), Some(95.0)),
        );
        let d = diagnose(Some(0.68), true, &samples).expect("diagnosis");
        assert_eq!(d.cause, SustainedCause::Undiagnosed);
        assert!(d.evidence.signals.contains(&SustainedSignal::FrequencyFell));
        assert!(d
            .evidence
            .signals
            .contains(&SustainedSignal::TemperatureRose));
        assert!(
            d.explanation.contains("temperature") || d.explanation.contains("C over"),
            "the corroborating heat must appear in the explanation: {}",
            d.explanation
        );
        assert!(d.evidence.frequency_drop.expect("drop") > 0.25);
    }

    /// The burstable-instance signature, and the one the market research calls
    /// the strongest argument for the profile existing.
    #[test]
    fn rising_steal_does_not_establish_a_credit_balance() {
        let samples = series(
            sample(0.2, Some(2900.0), None),
            sample(62.0, Some(2900.0), None),
        );
        let d = diagnose(Some(0.38), true, &samples).expect("diagnosis");
        assert_eq!(d.cause, SustainedCause::Undiagnosed);
        assert!(d.evidence.signals.contains(&SustainedSignal::StealRose));
        assert!(d.explanation.contains("credit"));
        assert!(d.evidence.steal_pct_closing > d.evidence.steal_pct_opening);
    }

    /// A guest with no `cpufreq` at all - the usual case on a VPS - must still
    /// reach the steal-based diagnosis rather than falling through to
    /// undiagnosed for want of a frequency reading.
    #[test]
    fn a_guest_without_a_frequency_reading_is_still_diagnosable() {
        let samples = series(sample(0.5, None, None), sample(40.0, None, None));
        let d = diagnose(Some(0.5), true, &samples).expect("diagnosis");
        assert_eq!(d.cause, SustainedCause::Undiagnosed);
        assert!(d.evidence.signals.contains(&SustainedSignal::StealRose));
        assert!(!d.explanation.contains("held steady"));
        assert!(d.evidence.frequency_drop.is_none());
    }

    /// Contention is erratic, not monotone. Steal that swings without rising
    /// must not be reported as a credit balance running out.
    #[test]
    fn erratic_steal_can_be_recorded_without_claiming_a_cause() {
        let mut samples = Vec::new();
        for i in 0..60 {
            // Oscillates between quiet and heavily contended throughout, so the
            // opening and closing means are the same and only the variance is
            // large.
            let steal = if i % 2 == 0 { 1.0 } else { 18.0 };
            samples.push(sample(steal, Some(2900.0), None));
        }
        let d = diagnose(Some(0.7), true, &samples).expect("diagnosis");
        assert_eq!(d.cause, SustainedCause::Undiagnosed);
        assert!(d.evidence.signals.contains(&SustainedSignal::StealVariable));
        assert!(!d.evidence.signals.contains(&SustainedSignal::StealRose));
        assert!(d.evidence.steal_pct_stddev > STEAL_VOLATILITY_PP);
    }

    /// The rule that keeps the other three honest.
    #[test]
    fn an_unexplained_decline_is_named_unexplained() {
        let samples = series(
            sample(0.1, Some(2900.0), Some(50.0)),
            sample(0.1, Some(2900.0), Some(50.0)),
        );
        let d = diagnose(Some(0.55), true, &samples).expect("diagnosis");
        assert_eq!(
            d.cause,
            SustainedCause::Undiagnosed,
            "a classifier that always names a cause is a guess with a measurement's authority"
        );
        // It must still be useful: point at the remaining candidate.
        assert!(d.explanation.contains("SLC") || d.explanation.contains("disk"));
    }

    #[test]
    fn a_falling_clock_and_rising_steal_can_coexist() {
        let samples = series(
            sample(0.0, Some(4000.0), Some(50.0)),
            sample(30.0, Some(2000.0), Some(90.0)),
        );
        let d = diagnose(Some(0.4), true, &samples).expect("diagnosis");
        assert_eq!(d.cause, SustainedCause::Undiagnosed);
        assert!(d.evidence.signals.contains(&SustainedSignal::FrequencyFell));
        assert!(d.evidence.signals.contains(&SustainedSignal::StealRose));
    }

    #[test]
    fn a_recovered_delta_can_still_begin_in_the_previous_cycle() {
        let good = sample(0.0, Some(2000.0), Some(50.0));
        let opening = vec![good.clone(); 4];
        let mut missing = good.clone();
        missing.cpu_unavailable = true;
        let mut raw = serde_json::to_value(sample(25.0, Some(2000.0), Some(90.0))).unwrap();
        raw["cpu_interval_ticks"] = 2.into();
        let recovered = serde_json::from_value(raw).unwrap();
        let closing = [missing, recovered, good.clone(), good.clone()];
        let measure = |slice| {
            gather(
                &opening,
                &Window {
                    slices: vec![&opening],
                    by_cycle: true,
                },
                &Window {
                    slices: vec![slice],
                    by_cycle: true,
                },
            )
        };
        // The second reading spans the boundary. Its temperature still
        // belongs to this cycle. The next two CPU intervals lie inside it.
        let evidence = measure(&closing);
        assert_eq!(evidence.steal_pct_closing, 0.0);
        assert_eq!(evidence.steal_windows_available, Some(true));
        assert!(!evidence.signals.contains(&SustainedSignal::StealRose));
        assert!(!evidence.signals.contains(&SustainedSignal::StealHigh));
        assert_eq!(evidence.temperature_rise_c, Some(10.0));
        assert_eq!(measure(&closing[..3]).steal_windows_available, Some(false));
    }

    #[test]
    fn missing_ticks_never_look_like_an_opening_window_with_zero_steal() {
        let mut first = sample(0.0, None, None);
        first.cpu_unavailable = true;
        let mut last = sample(15.0, None, None);
        last.cgroup_cpu = Some(darcbench_protocol::events::CgroupCpuInterval {
            elapsed_usec: 1_000_000,
            usage_usec: 900_000,
            periods: Some(10),
            throttled_periods: Some(2),
            throttled_usec: Some(50_000),
        });
        let d = diagnose(Some(0.6), true, &series(first, last)).unwrap();
        assert_eq!(d.evidence.steal_windows_available, Some(false));
        assert_eq!(
            d.evidence.signals,
            vec![SustainedSignal::StealHigh, SustainedSignal::CgroupThrottled]
        );
        assert!(!d.evidence.signals.contains(&SustainedSignal::StealRose));
        assert!(d.explanation.contains("15.0%"));
        assert!(d.explanation.contains("Too few"));
    }

    /// No telemetry at all must not panic or fabricate evidence.
    #[test]
    fn an_empty_telemetry_series_yields_an_undiagnosed_decline() {
        let d = diagnose(Some(0.5), true, &[]).expect("diagnosis");
        assert_eq!(d.cause, SustainedCause::Undiagnosed);
        assert_eq!(d.evidence.samples, 0);
        assert!(d.evidence.frequency_drop.is_none());
    }

    #[test]
    fn whole_run_variation_survives_missing_endpoint_samples() {
        let mut ticks = vec![sample(0.0, None, None); 12];
        for tick in &mut ticks[..4] {
            tick.cpu_unavailable = true;
        }
        ticks[5].cpu_steal_pct = 50.0;
        ticks[6].cpu_steal_pct = 60.0;
        let d = diagnose(Some(1.0), false, &ticks).unwrap();
        assert_eq!(d.evidence.signals, [SustainedSignal::StealVariable]);
        assert_eq!(d.evidence.steal_windows_available, Some(false));
        assert_eq!(d.cause, SustainedCause::Sustained);
        assert!(d.explanation.contains("thirds of recorded ticks"));
    }

    #[test]
    fn invalid_readings_and_empty_intervals_do_not_produce_signals() {
        let first = sample(1.0, Some(3300.0), Some(43.0));
        let mut last = sample(101.0, Some(0.0), Some(151.0));
        last.cgroup_cpu = Some(darcbench_protocol::events::CgroupCpuInterval {
            elapsed_usec: 0,
            usage_usec: 0,
            periods: None,
            throttled_periods: Some(1),
            throttled_usec: None,
        });
        let d = diagnose(Some(0.8), true, &series(first, last)).unwrap();
        assert_eq!(d.evidence.steal_windows_available, Some(false));
        assert!(d.evidence.signals.is_empty());
        assert!(d.evidence.temperature_rise_c.is_none());
        assert!(d.evidence.frequency_drop.is_none());
        assert!(diagnose(Some(f64::NAN), true, &[]).is_none());
    }
}
