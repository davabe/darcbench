//! The measurement harness every module shares: calibration and the
//! repetition loop.
//!
//! Both live here rather than in each module because they encode measurement
//! policy, not workload detail. The rule that a repetition below
//! [`MIN_REP_MS`] is timer noise, the rule that warm-ups are streamed but never
//! scored, and the search that decides how much work a repetition should
//! contain are the same decisions whatever is being measured - and a module
//! that quietly diverged from them would produce numbers that look comparable
//! and are not.
//!
//! # Visibility
//!
//! [`calibrate_with`], [`time_reps`] and [`RepOutcome`] are `pub` rather than
//! `pub(crate)` because the server line's modules call them from
//! `darcbench-modules`, across the crate boundary introduced by
//! [ADR-0015](../../../docs/adr/0015-two-product-lines-one-engine.md).
//! [`MIN_REP_MS`] and [`MAX_CALIBRATION_ITERATIONS`] stay `pub(crate)`: nothing
//! outside this crate reads them, and measurement policy is not a number a
//! consumer should be able to branch on.

use darcbench_protocol::metrics::{MetricSample, Warning, WarningCode};
use darcbench_protocol::stats::{separated_band_switches, summarize};
use serde_json::{json, Map, Value};

use crate::module::{ModuleError, ModuleParams, ModuleReporter};

/// Minimum acceptable repetition duration. Below this, timer resolution and
/// scheduler noise dominate and the sample is not trustworthy.
pub(crate) const MIN_REP_MS: f64 = 20.0;

/// Ceiling on calibration iterations, so a pathologically slow or throttled
/// machine cannot make a single repetition run unboundedly long.
pub(crate) const MAX_CALIBRATION_ITERATIONS: u64 = 1 << 24;

/// Largest factor by which the calibration search may grow its probe in one
/// step.
///
/// Bounded so a reading taken at an untrustworthy duration - where timer
/// granularity, not work, dominates - cannot launch a probe orders of magnitude
/// too large.
const MAX_CALIBRATION_GROWTH: f64 = 16.0;

/// Finds an iteration count whose execution takes approximately `target_ms`.
///
/// `probe` runs the workload for a given iteration count and returns the
/// elapsed wall-clock milliseconds.
///
/// The search grows a probe from one iteration until it exceeds a quarter of
/// the target - the point at which the timer reading can be trusted - then
/// extrapolates linearly. Starting small rather than large means a slow machine
/// is never asked to do an enormous amount of work just to discover that it is
/// slow.
///
/// # Why the step is proportional rather than a fixed doubling
///
/// Doubling needs `log2(n)` probes, and for the cheapest workloads `n` is in
/// the tens of thousands: roughly nineteen probes per shape. On a
/// multi-threaded shape each probe spawns a thread per logical CPU, so on a
/// wide machine the search burned hundreds of thread spawns timing amounts of
/// work that were almost entirely spawn overhead. Stepping towards the
/// trustworthy duration converges in a handful of probes instead, and because
/// the probes it skips are the small ones it also cuts calibration's own
/// wall-clock cost.
pub fn calibrate_with(
    target_ms: u64,
    reporter: &dyn ModuleReporter,
    mut probe: impl FnMut(u64) -> f64,
) -> Result<u64, ModuleError> {
    try_calibrate_with(target_ms, reporter, |iterations| Ok(probe(iterations)))
}

/// A failed probe supplies neither an elapsed time nor an iteration count.
pub fn try_calibrate_with(
    target_ms: u64,
    reporter: &dyn ModuleReporter,
    probe: impl FnMut(u64) -> Result<f64, ModuleError>,
) -> Result<u64, ModuleError> {
    try_calibrate_with_limit(target_ms, reporter, MAX_CALIBRATION_ITERATIONS, probe)
}

/// Apply a workload-specific ceiling to every probe and to the selected
/// repetition. With at least doubling growth, all probes before the final
/// clamp sum to less than twice the ceiling. Including the last probe keeps
/// total calibration work below three full repetitions at the limit.
pub fn try_calibrate_with_limit(
    target_ms: u64,
    reporter: &dyn ModuleReporter,
    limit: u64,
    mut probe: impl FnMut(u64) -> Result<f64, ModuleError>,
) -> Result<u64, ModuleError> {
    if limit == 0 {
        return Err(ModuleError::Precondition(
            "calibration needs a positive iteration budget".into(),
        ));
    }
    let limit = limit.min(MAX_CALIBRATION_ITERATIONS);
    let target = target_ms as f64;
    // Below this the reading is scheduler noise rather than a measurement.
    let trustworthy = target / 4.0;
    let mut iterations = 1u64;

    loop {
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let elapsed_ms = probe(iterations)?;
        if elapsed_ms >= trustworthy {
            let scale = target / elapsed_ms.max(0.001);
            let scaled = (iterations as f64 * scale).round() as u64;
            return Ok(scaled.clamp(1, limit));
        }
        if iterations >= limit {
            return Ok(limit);
        }
        let growth = if elapsed_ms > 0.0 {
            (trustworthy / elapsed_ms).clamp(2.0, MAX_CALIBRATION_GROWTH)
        } else {
            MAX_CALIBRATION_GROWTH
        };
        // `growth` is at least 2.0, so the probe always grows; the explicit
        // `max` guards against the search stalling should rounding ever
        // conspire to return the current value.
        let next = ((iterations as f64) * growth) as u64;
        iterations = next.max(iterations.saturating_add(1)).min(limit);
    }
}

/// A scheduling pause on an early probe can make a single operation look
/// expensive enough to end calibration. Only confirm a batch that would
/// end the search. Keep every timer in order, including the disputed ones.
pub fn try_calibrate_confirmed(
    target_ms: u64,
    reporter: &dyn ModuleReporter,
    mut measure: impl FnMut(u64) -> Result<f64, ModuleError>,
) -> Result<(u64, Vec<Value>), ModuleError> {
    let threshold = target_ms as f64 / 4.0;
    let mut probes = Vec::new();
    let iterations = try_calibrate_with(target_ms, reporter, |n| {
        let mut sample = || {
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            let ms = measure(n)?;
            if !ms.is_finite() || ms <= 0.0 {
                return Err(ModuleError::Workload("invalid calibration timer".into()));
            }
            Ok(ms)
        };
        let first = sample()?;
        let mut times = vec![first];
        let elapsed = if first < threshold {
            first
        } else {
            let second = sample()?;
            times.push(second);
            if second < threshold || first.max(second) > 2.0 * first.min(second) {
                let third = sample()?;
                times.push(third);
                let mut ordered = [first, second, third];
                ordered.sort_by(f64::total_cmp);
                ordered[1]
            } else {
                (first + second) / 2.0
            }
        };
        probes.push(json!({"iterations":n, "elapsed_ms":times}));
        Ok(elapsed)
    })?;
    Ok((iterations, probes))
}

/// Use phase-local numbers for both completed metrics and partial diagnostics.
/// The first measured repetition is always zero, regardless of the warm-up count.
pub(crate) fn completed_sample(
    rep: u32,
    warmup_reps: u32,
    value: f64,
    duration_ms: f64,
) -> MetricSample {
    let warmup = rep < warmup_reps;
    MetricSample {
        rep: if warmup { rep } else { rep - warmup_reps },
        warmup,
        value,
        duration_ms,
    }
}

/// What the repetition loop produced for one metric.
pub struct RepOutcome {
    /// Every repetition, warm-ups included and flagged.
    pub samples: Vec<MetricSample>,
    /// Values from the measured (non-warm-up) repetitions only.
    pub measured: Vec<f64>,
    /// Validation warnings raised during the loop.
    pub warnings: Vec<Warning>,
}

/// Runs the warm-up and measured repetitions for one metric, streaming each to
/// the reporter.
///
/// `run_rep` executes a single repetition and returns
/// `(value_in_the_metric_unit, wall_clock_ms)`.
///
/// `completed_units` and `total_units` position this metric within the module
/// so the streamed progress fraction is monotonic across the whole module
/// rather than restarting per metric.
#[allow(clippy::too_many_arguments)]
pub fn time_reps(
    params: &ModuleParams,
    reporter: &dyn ModuleReporter,
    metric_key: &str,
    unit: &str,
    completed_units: f64,
    total_units: f64,
    run_rep: impl FnMut(u32) -> (f64, f64),
) -> Result<RepOutcome, ModuleError> {
    // All I/O modules retain fixed budgets, even on an adaptive profile.
    Repetitions::fixed(params).measure(
        reporter,
        metric_key,
        unit,
        completed_units,
        total_units,
        run_rep,
    )
}

/// Like time_reps, with a fallible worker or allocation step. Fixed I/O
/// schedules stop at the failed repetition without inventing a zero sample.
pub fn try_time_reps(
    params: &ModuleParams,
    reporter: &dyn ModuleReporter,
    metric_key: &str,
    unit: &str,
    completed_units: f64,
    total_units: f64,
    run_rep: impl FnMut(u32) -> Result<(f64, f64), ModuleError>,
) -> Result<RepOutcome, ModuleError> {
    Repetitions::fixed(params).try_measure(
        reporter,
        metric_key,
        unit,
        completed_units,
        total_units,
        run_rep,
    )
}

/// One policy per module run. A metric gets exactly one stability check at
/// its planned sample count. No repeated peeking or best-of-two selection.
pub(crate) struct Repetitions<'a> {
    params: &'a ModuleParams,
    bound: Option<f64>,
    screen_bands: bool,
    extended: Map<String, Value>,
}

impl<'a> Repetitions<'a> {
    fn fixed(params: &'a ModuleParams) -> Self {
        Self {
            params,
            bound: None,
            screen_bands: false,
            extended: Map::new(),
        }
    }

    pub(crate) fn cpu_memory(params: &'a ModuleParams, bound: f64) -> Self {
        Self {
            bound: params.adaptive_cpu_memory.then_some(bound),
            screen_bands: true,
            ..Self::fixed(params)
        }
    }

    pub(crate) fn evidence(self) -> Value {
        json!({
            "base_reps": self.params.measured_reps,
            "max_reps": u64::from(self.params.measured_reps) * if self.bound.is_some() { 2 } else { 1 },
            "stability_bound": self.bound,
            "extended": self.extended
        })
    }

    fn check_base(&mut self, key: &str, measured: &[f64]) -> Result<Option<Warning>, ModuleError> {
        let Some(bound) = self.bound else {
            return Ok(None);
        };
        let initial = summarize(measured).ok_or_else(|| ModuleError::NoSamples(key.to_string()))?;
        if !initial.is_unstable(bound) {
            return Ok(None);
        }

        self.extended.insert(
            key.to_string(),
            json!({
                "initial_cv": initial.cv,
                "initial_relative_mad": initial.relative_mad(),
                "additional_reps": self.params.measured_reps
            }),
        );
        Ok(Some(Warning {
            code: WarningCode::Informational,
            metric_key: Some(key.to_string()),
            message: format!(
                "Initial spread exceeded the {:.0}% bound for `{key}`. Adding {} repetitions and retaining all samples.",
                bound * 100.0, self.params.measured_reps
            ),
        }))
    }

    pub(crate) fn measure(
        &mut self,
        reporter: &dyn ModuleReporter,
        metric_key: &str,
        unit: &str,
        completed_units: f64,
        total_units: f64,
        mut run_rep: impl FnMut(u32) -> (f64, f64),
    ) -> Result<RepOutcome, ModuleError> {
        self.try_measure(
            reporter,
            metric_key,
            unit,
            completed_units,
            total_units,
            |rep| Ok(run_rep(rep)),
        )
    }

    /// Propagate worker failures before retaining or streaming a repetition.
    pub(crate) fn try_measure(
        &mut self,
        reporter: &dyn ModuleReporter,
        metric_key: &str,
        unit: &str,
        completed_units: f64,
        total_units: f64,
        mut run_rep: impl FnMut(u32) -> Result<(f64, f64), ModuleError>,
    ) -> Result<RepOutcome, ModuleError> {
        let params = self.params;
        let total_reps = u64::from(params.warmup_reps) + u64::from(params.measured_reps);
        let budget = if self.bound.is_some() {
            params.cpu_memory_rep_budget()
        } else {
            total_reps
        };
        let mut limit = u32::try_from(budget)
            .map_err(|_| ModuleError::Precondition("repetition budget overflow".into()))?;
        let mut samples = Vec::with_capacity(total_reps as usize);
        let mut measured = Vec::with_capacity(params.measured_reps as usize);
        let mut warnings = Vec::new();

        let mut rep = 0;
        while rep < limit {
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            let (value, duration_ms) = run_rep(rep)?;
            let sample = completed_sample(rep, params.warmup_reps, value, duration_ms);
            let warmup = sample.warmup;

            // A warm-up that came in short is expected - caches are still cold.
            // A *measured* repetition that did is a calibration failure, and the
            // sample is kept and flagged rather than silently trusted.
            if !warmup && duration_ms < MIN_REP_MS {
                warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "repetition of `{metric_key}` completed in {duration_ms:.1} ms, below the \
                     {MIN_REP_MS} ms floor; calibration failed to reach a trustworthy duration"
                    ),
                    metric_key: Some(metric_key.to_string()),
                });
            }

            samples.push(sample);
            if !warmup {
                measured.push(value);
            }
            // Decide before reporting the last base sample. A stable metric
            // finishes its slice here. An extended metric still has room to
            // advance, without walking progress backwards or repeating warm-ups.
            if u64::from(rep + 1) == total_reps {
                if let Some(warning) = self.check_base(metric_key, &measured)? {
                    reporter.warn(warning.clone());
                    warnings.push(warning);
                } else {
                    limit = rep + 1;
                }
            }
            let progress = (completed_units + (rep + 1) as f64 / limit as f64) / total_units;
            reporter.sample(
                metric_key,
                unit,
                rep,
                warmup,
                value,
                duration_ms,
                progress.clamp(0.0, 1.0),
            );
            rep += 1;
        }

        // A stop inside the final repetition has no next iteration to catch
        // it. Keep its streamed observation and withhold the completed result.
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        // Classify the complete sequence once, after the repetition decision.
        // A low MAD can coexist with a recurring second performance level.
        if self.screen_bands {
            if let Some(switches) = separated_band_switches(&measured) {
                let warning = Warning {
                    code: WarningCode::Informational,
                    metric_key: Some(metric_key.to_string()),
                    message: format!(
                        "Measured two separated bands for `{metric_key}` ({} observations, transition count {switches}). Review the sequence alongside the median.",
                        measured.len()
                    ),
                };
                reporter.warn(warning.clone());
                warnings.push(warning);
            }
        }
        Ok(RepOutcome {
            samples,
            measured,
            warnings,
        })
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::module::NullReporter;
    use std::cell::Cell;

    #[test]
    fn a_cold_first_batch_does_not_create_a_rate_cliff_at_one_quarter_target() {
        let batch = |initial: f64| {
            let mut first = true;
            try_calibrate_confirmed(200, &NullReporter::default(), |n| {
                Ok(if std::mem::take(&mut first) {
                    initial
                } else {
                    10.0 + 5.0 * n as f64
                })
            })
            .unwrap()
            .0
        };
        let rate = |n: u64| n as f64 * 1000.0 / (10.0 + 5.0 * n as f64);
        let (below, at) = (batch(49.9), batch(50.0));
        assert!(
            (rate(at) / rate(below) - 1.0).abs() < 0.05,
            "batch jumped from {below} to {at}"
        );
    }

    #[test]
    fn confirmation_preserves_every_timer_and_propagates_cancellation_and_failure() {
        let mut timers = [50.0, 15.0, 15.0, 25.0, 40.0, 70.0, 70.0].into_iter();
        let reporter = NullReporter::default();
        let (count, trace) =
            try_calibrate_confirmed(200, &reporter, |_| Ok(timers.next().unwrap())).unwrap();
        assert_eq!(count, 34);
        assert_eq!(
            trace,
            vec![
                json!({"iterations":1,"elapsed_ms":[50.0,15.0,15.0]}),
                json!({"iterations":3,"elapsed_ms":[25.0]}),
                json!({"iterations":6,"elapsed_ms":[40.0]}),
                json!({"iterations":12,"elapsed_ms":[70.0,70.0]}),
            ]
        );

        let mut calls = 0;
        let result = try_calibrate_confirmed(200, &reporter, |_| {
            calls += 1;
            match calls {
                1 => Ok(50.0),
                2 => Ok(101.0),
                _ => Err(ModuleError::Workload("probe failed".into())),
            }
        });
        assert!(matches!(result, Err(ModuleError::Workload(_))));
        assert_eq!(calls, 3);
        let result = try_calibrate_confirmed(200, &reporter, |_| {
            reporter.cancel();
            Ok(50.0)
        });
        assert!(matches!(result, Err(ModuleError::Cancelled)));
    }

    /// Calibration must converge in a handful of probes.
    ///
    /// Regression: the search doubled from a single iteration, so for the
    /// cheapest workloads it needed ~19 probes to reach a duration the timer
    /// could be trusted at. Every one of those probes on a multi-threaded shape
    /// spawns a thread per logical CPU, so on a wide machine the search burned
    /// hundreds of thread spawns measuring almost pure spawn overhead. This
    /// bound is what stops that regressing.
    #[test]
    fn calibration_converges_in_a_bounded_number_of_probes() {
        // A modelled workload at 100 ns per iteration: reaching a quarter of a
        // 200 ms target takes 500_000 iterations, which is 19 doublings from 1.
        let probes = Cell::new(0usize);
        let iterations = calibrate_with(200, &NullReporter::default(), |n| {
            probes.set(probes.get() + 1);
            n as f64 * 100.0 / 1_000_000.0
        })
        .expect("calibrate");

        assert!(
            probes.get() <= 10,
            "calibration used {} probes; doubling from 1 would need ~19, and each probe on a \
             multi-threaded shape spawns a thread per logical CPU",
            probes.get()
        );
        assert!(probes.get() >= 2, "calibration must search, not guess");
        // 200 ms at 100 ns per iteration is 2_000_000 iterations.
        assert_eq!(iterations, 2_000_000);
    }

    #[test]
    fn calibration_lands_on_the_requested_duration() {
        // Costs for which the target is reachable inside the iteration
        // ceiling: 300 ms over 2^24 iterations needs at least ~18 ns each.
        for nanos in [20.0, 1_000.0, 250_000.0] {
            let iterations = calibrate_with(300, &NullReporter::default(), |n| {
                n as f64 * nanos / 1_000_000.0
            })
            .expect("calibrate");
            let modelled_ms = iterations as f64 * nanos / 1_000_000.0;
            assert!(
                (modelled_ms - 300.0).abs() < 1.0,
                "at {nanos} ns per iteration, {iterations} iterations model {modelled_ms:.1} ms"
            );
        }
    }

    /// A repetition may come in short of the target rather than exceed the
    /// iteration ceiling. The floor check in [`time_reps`] is what decides
    /// whether the resulting duration is still trustworthy.
    #[test]
    fn the_iteration_ceiling_wins_over_the_target_duration() {
        let iterations = calibrate_with(300, &NullReporter::default(), |n| {
            // 1 ns per iteration: 300 ms would need 300 million iterations.
            n as f64 / 1_000_000.0
        })
        .expect("calibrate");
        assert_eq!(iterations, MAX_CALIBRATION_ITERATIONS);
    }

    #[test]
    fn a_workload_slower_than_the_target_is_asked_for_one_iteration() {
        let iterations =
            calibrate_with(20, &NullReporter::default(), |n| n as f64 * 50.0).expect("calibrate");
        assert_eq!(iterations, 1);
    }

    /// A workload so cheap that no iteration count reaches the target must stop
    /// at the declared ceiling rather than search forever.
    #[test]
    fn calibration_terminates_at_the_iteration_ceiling() {
        let probes = Cell::new(0usize);
        let iterations = calibrate_with(1_000, &NullReporter::default(), |_| {
            probes.set(probes.get() + 1);
            // Always immeasurable, whatever it is asked to run.
            0.0
        })
        .expect("calibrate");
        assert_eq!(iterations, MAX_CALIBRATION_ITERATIONS);
        assert!(
            probes.get() < 40,
            "the search must not grind: {} probes",
            probes.get()
        );
    }

    #[test]
    fn an_iteration_budget_bounds_all_calibration_work_including_rounding() {
        let reporter = NullReporter::default();
        assert!(try_calibrate_with_limit(200, &reporter, 0, |_| unreachable!()).is_err());
        for limit in [1, 2, 3, 7, 17, 63, 1025, 8192, 8193, u64::MAX] {
            for ms in [0.0, 0.001, 3.9, 17.0, 31.0, 49.999, 50.0, 500.0] {
                let mut probes = vec![];
                let selected = try_calibrate_with_limit(200, &reporter, limit, |n| {
                    probes.push(n);
                    Ok(ms)
                })
                .expect("bounded calibration");
                let bound = limit.min(MAX_CALIBRATION_ITERATIONS);
                assert!((1..=bound).contains(&selected));
                assert!(probes.iter().all(|&n| (1..=bound).contains(&n)));
                assert!(probes.len() <= 25);
                assert!(probes.iter().sum::<u64>() < 3 * bound);
            }
        }
        let selected = try_calibrate_with_limit(200, &reporter, 8192, |n| Ok(n as f64 * 0.01))
            .expect("scaled iteration count");
        assert_eq!(selected, 8192);
    }

    #[test]
    fn calibration_is_cancellable() {
        let reporter = NullReporter::default();
        reporter.cancel();
        assert!(matches!(
            calibrate_with(200, &reporter, |_| 0.0),
            Err(ModuleError::Cancelled)
        ));
    }

    fn params(warmup: u32, measured: u32) -> ModuleParams {
        ModuleParams {
            warmup_reps: warmup,
            measured_reps: measured,
            adaptive_cpu_memory: false,
            target_rep_ms: 100,
            threads: 1,
            facts: Default::default(),
            scratch_dir: None,
            scratch_disks: Default::default(),
        }
    }

    #[test]
    fn only_standard_and_deep_budget_for_a_second_cpu_memory_batch() {
        use darcbench_protocol::Profile::*;
        for (profile, budget) in [
            (Quick, 6),
            (ReadOnly, 6),
            (Endurance, 6),
            (Custom, 6),
            (WebOnly, 9),
            (Standard, 16),
            (Deep, 25),
        ] {
            let p = ModuleParams::for_profile(profile);
            assert_eq!(p.cpu_memory_rep_budget(), budget, "{profile:?}");
        }
    }

    #[test]
    fn band_screen_preserves_the_repetition_budget_and_all_observations() {
        use darcbench_protocol::Profile;
        for profile in [Profile::Quick, Profile::Standard, Profile::Endurance] {
            let params = ModuleParams::for_profile(profile);
            let mut policy = Repetitions::cpu_memory(&params, 0.15);
            let run = |i: u32| {
                let rate = match i.checked_sub(params.warmup_reps) {
                    None => 1.0,
                    Some(1 | 3) => 40.0,
                    _ => 20.0,
                };
                (rate, 50.0)
            };
            let reporter = NullReporter::default();
            let outcome = policy
                .measure(&reporter, "copy", "MiB/s", 0.0, 1.0, run)
                .unwrap();
            assert_eq!(outcome.measured.len(), params.measured_reps as usize);
            assert_eq!(outcome.warnings.len(), 1);
            let warning = &outcome.warnings[0];
            assert_eq!(warning.metric_key.as_deref(), Some("copy"));
            assert_eq!(warning.code, WarningCode::Informational);
            assert!(warning.message.contains("transition count 4"));
            assert_eq!(policy.evidence()["extended"], json!({}));
            let io = time_reps(&params, &reporter, "io", "MiB/s", 0.0, 1.0, run).unwrap();
            assert_eq!(io.samples, outcome.samples);
            assert!(io.warnings.is_empty());
        }
    }

    #[test]
    fn a_single_spike_does_not_buy_a_second_batch() {
        let p = ModuleParams::for_profile(darcbench_protocol::Profile::Standard);
        let mut policy = Repetitions::cpu_memory(&p, 0.15);
        let result = policy
            .measure(&NullReporter::default(), "test", "u", 0.0, 1.0, |i| {
                (if i == 3 { 1.0 } else { 100.0 }, 50.0)
            })
            .expect("sample");
        assert_eq!(result.measured.len(), 7);
        assert!(summarize(&result.measured).unwrap().cv.unwrap() > 0.15);
        assert!(result.warnings.is_empty());
        assert_eq!(policy.evidence()["extended"], json!({}));
    }

    #[test]
    fn unstable_runs_extend_once_and_keep_the_first_batch_and_short_samples() {
        let p = ModuleParams::for_profile(darcbench_protocol::Profile::Deep);
        let mut policy = Repetitions::cpu_memory(&p, 0.15);
        let noisy = |i| (10.0 * i as f64, if i == 3 { 12.0 } else { 50.0 });
        let result = policy
            .measure(&NullReporter::default(), "test", "u", 0.0, 1.0, noisy)
            .expect("sample");
        assert_eq!(result.measured.len(), 22);
        assert_eq!(result.samples.len(), 25);
        assert!(result.samples.iter().enumerate().all(|(i, s)| {
            s.rep as usize == if i < 3 { i } else { i - 3 } && s.warmup == (i < 3)
        }));
        assert_eq!(result.measured[0], 30.0);
        assert_eq!(result.measured[21], 240.0);
        let summary = summarize(&result.measured).unwrap();
        assert_eq!(summary.median, 135.0);
        assert!(summary.is_unstable(0.15));
        assert_eq!(result.warnings.len(), 2);
        assert_eq!(result.warnings[0].code, WarningCode::ValidationFailed);
        let initial = summarize(&result.measured[..11]).unwrap();
        let evidence = policy.evidence();
        assert_eq!(
            evidence["extended"]["test"]["initial_cv"],
            json!(initial.cv)
        );
        assert_eq!(evidence["extended"]["test"]["additional_reps"], 11);
        assert_eq!(evidence["max_reps"], 22);
        let io = time_reps(&p, &NullReporter::default(), "io", "u", 0.0, 1.0, noisy).unwrap();
        assert_eq!(io.measured.len(), 11);
    }

    #[test]
    fn operator_cancellation_interrupts_the_extra_batch() {
        let p = ModuleParams::for_profile(darcbench_protocol::Profile::Standard);
        let reporter = NullReporter::default();
        let mut policy = Repetitions::cpu_memory(&p, 0.15);
        let result = policy.measure(&reporter, "test", "u", 0.0, 1.0, |i| {
            if i == 9 {
                reporter.cancel();
            }
            (10.0 * i as f64, 50.0)
        });
        assert!(matches!(result, Err(ModuleError::Cancelled)));
    }

    #[test]
    fn warmups_are_streamed_but_never_summarised() {
        let outcome = time_reps(
            &params(2, 5),
            &NullReporter::default(),
            "demo.single",
            "MiB/s",
            0.0,
            1.0,
            |rep| (100.0 + rep as f64, 50.0),
        )
        .expect("reps");

        assert_eq!(
            outcome.samples.len(),
            7,
            "warm-ups are retained as evidence"
        );
        assert_eq!(outcome.samples.iter().filter(|s| s.warmup).count(), 2);
        assert_eq!(
            outcome
                .samples
                .iter()
                .map(|sample| (sample.rep, sample.warmup))
                .collect::<Vec<_>>(),
            vec![
                (0, true),
                (1, true),
                (0, false),
                (1, false),
                (2, false),
                (3, false),
                (4, false)
            ]
        );
        assert_eq!(outcome.measured.len(), 5, "warm-ups are not scored");
        assert_eq!(
            outcome.measured[0], 102.0,
            "measurement starts after warm-up"
        );
        assert!(outcome.warnings.is_empty());
    }

    #[test]
    fn a_short_measured_repetition_is_flagged_but_a_short_warmup_is_not() {
        let outcome = time_reps(
            &params(1, 3),
            &NullReporter::default(),
            "demo.single",
            "MiB/s",
            0.0,
            1.0,
            // Every repetition finishes far below the floor.
            |_| (1.0, MIN_REP_MS / 4.0),
        )
        .expect("reps");
        assert_eq!(
            outcome.warnings.len(),
            3,
            "one per measured repetition, none for the warm-up"
        );
        assert!(outcome
            .warnings
            .iter()
            .all(|w| w.code == WarningCode::ValidationFailed));
    }

    #[test]
    fn streamed_progress_stays_inside_the_metric_slice() {
        use std::sync::Mutex;
        #[derive(Default)]
        struct Recorder(Mutex<Vec<f64>>);
        impl ModuleReporter for Recorder {
            fn sample(&self, _: &str, _: &str, _: u32, _: bool, _: f64, _: f64, progress: f64) {
                if let Ok(mut seen) = self.0.lock() {
                    seen.push(progress);
                }
            }
            fn warn(&self, _: Warning) {}
            fn is_cancelled(&self) -> bool {
                false
            }
        }

        let recorder = Recorder::default();
        // The third metric of four: progress must run through (0.5, 0.75].
        time_reps(
            &params(1, 3),
            &recorder,
            "demo.single",
            "u",
            2.0,
            4.0,
            |_| (1.0, 50.0),
        )
        .expect("reps");

        let seen = recorder.0.lock().expect("lock").clone();
        assert_eq!(seen.len(), 4);
        assert!(
            seen.windows(2).all(|w| w[0] < w[1]),
            "progress must advance"
        );
        assert!(seen.iter().all(|p| (0.5..=0.75).contains(p)), "{seen:?}");

        let p = ModuleParams::for_profile(darcbench_protocol::Profile::Standard);
        let mut policy = Repetitions::cpu_memory(&p, 0.15);
        let recorder = Recorder::default();
        policy
            .measure(&recorder, "noisy", "u", 0.0, 2.0, |i| {
                (10.0 * i as f64, 50.0)
            })
            .unwrap();
        policy
            .measure(&recorder, "stable", "u", 1.0, 2.0, |_| (10.0, 50.0))
            .unwrap();
        let seen = recorder.0.lock().unwrap();
        assert_eq!(seen.len(), 16 + 9);
        assert_eq!(seen[15], 0.5);
        assert_eq!(seen[24], 1.0);
        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn cancellation_in_the_last_repetition_cannot_complete_the_metric() {
        let reporter = NullReporter::default();
        let outcome = time_reps(&params(1, 5), &reporter, "test", "u", 0.0, 1.0, |i| {
            if i == 5 {
                reporter.cancel();
            }
            (1.0, 24.0)
        });
        assert!(matches!(outcome, Err(ModuleError::Cancelled)));
    }

    #[test]
    fn the_repetition_loop_is_cancellable() {
        let reporter = NullReporter::default();
        reporter.cancel();
        assert!(matches!(
            time_reps(
                &params(1, 5),
                &reporter,
                "demo.single",
                "u",
                0.0,
                1.0,
                |_| (1.0, 50.0)
            ),
            Err(ModuleError::Cancelled)
        ));
    }
}
