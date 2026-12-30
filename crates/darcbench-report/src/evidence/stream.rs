//! Compare live observations to the corresponding signed measurements.
//! A harness invocation emits one stream. Derived metrics computed from
//! those same invocations do not add events.

use darcbench_protocol::{
    events::ModuleSampleEvent, metrics::ModuleStatus, MetricSample, ModuleResult, Profile,
};
use serde::Deserialize;
use serde_json::Value;

use super::{
    contracts,
    io_validation::{storage, web::SHAPES},
    kernel_stream::Kernel,
    schedule, workers,
};

#[derive(Clone, Copy)]
enum Source {
    Kernel(Kernel),
    Storage,
    Web,
    Network,
    Services(&'static [contracts::Rule]),
}

fn source(m: &ModuleResult) -> Option<Source> {
    Some(match (m.module.id.as_str(), m.module.version.as_str()) {
        ("cpu.mixed", "1.1.1" | "1.1.2" | "1.2.0" | "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0") => {
            Source::Kernel(Kernel::Cpu)
        }
        ("memory.bandwidth", "3.0.0" | "3.0.1" | "3.1.0" | "3.1.1" | "3.1.2" | "4.0.0") => {
            Source::Kernel(Kernel::Memory)
        }
        ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0") => {
            Source::Storage
        }
        ("web.static", "2.0.0" | "2.0.1" | "2.1.0" | "2.1.1" | "2.1.2" | "2.2.0") => Source::Web,
        ("network.transfer", "3.0.0" | "4.0.0" | "4.0.1") => Source::Network,
        (id, version) => Source::Services(contracts::rules(id, version)?),
    })
}

/// All current sample streams are sequential harness invocations, even
/// when the measured work internally runs on many workers. New concurrent
/// emitters would need separate clocks for each independent stream.
pub(crate) fn sequential(m: &ModuleResult) -> bool {
    source(m).is_some()
}

/// Bound retained observations using the signed result or its frozen
/// harness schedule. Never reserve memory from a declared event count.
pub(crate) fn limit(m: &ModuleResult, profile: Profile) -> Option<usize> {
    let (warm, measured, _) = schedule(profile);
    let count = warm + measured;
    Some(match source(m)? {
        Source::Storage => storage::KEYS.len() * count,
        Source::Kernel(kernel) => kernel.limit(profile),
        Source::Web => (SHAPES.len() + 1) * count,
        Source::Network => 3 * count,
        Source::Services(rules) => {
            rules
                .iter()
                .filter(|r| matches!(r.3, contracts::Observation::Runtime))
                .count()
                * count
        }
    })
}

pub(crate) fn interrupted(m: &ModuleResult) -> bool {
    matches!(m.status, ModuleStatus::Failed | ModuleStatus::Cancelled)
}

/// Interrupted producers can lose the probe trace. Charge only elapsed
/// time implied by the first observation in a series. The median tiebreak
/// also requires two qualifying readings to confirm a threshold crossing.
pub(crate) fn setup_floor_ms(
    m: &ModuleResult,
    sample: &ModuleSampleEvent,
    profile: Profile,
) -> Option<f64> {
    if !interrupted(m) {
        return super::calibration_floor_ms(m, &sample.metric_key, profile);
    }
    let target = schedule(profile).2;
    Some(match source(m)? {
        Source::Web if sample.metric_key == "latency.small_mean" => target.max(300) as f64,
        Source::Kernel(kernel) if kernel.proves_uncapped(sample) => {
            let probes = if super::confirmed_kernel(m) { 2.0 } else { 1.0 };
            probes * target as f64 / 4.0
        }
        _ => 0.0,
    })
}

pub(crate) fn matches_attempt(
    result: &ModuleResult,
    profile: Profile,
    logical_cpus: usize,
    samples: &[ModuleSampleEvent],
) -> bool {
    let Some(source) = source(result) else {
        // Unknown versions have no frozen stream contract.
        return true;
    };
    if matches!(source, Source::Storage)
        && !storage::matches_prefix(samples, profile, &result.module.version)
    {
        return false;
    }
    if let Source::Kernel(kernel) = source {
        let threads = workers::fixed(result).then_some(logical_cpus);
        if !kernel.matches_prefix(profile, threads, samples) {
            return false;
        }
    }
    if interrupted(result) {
        // An interrupted invocation need not publish a metric or its plan.
        return match source {
            Source::Web => {
                let phase = schedule(profile).2.max(300) as f64;
                let shapes = SHAPES
                    .into_iter()
                    .map(|(key, unit, _)| (key, unit))
                    .chain([("latency.small_mean", "ms")]);
                let (warm, measured, _) = schedule(profile);
                let count = warm + measured;
                let has_capacity = enough_successes(&samples[..count.min(samples.len())]);
                (samples.len() <= SHAPES.len() * count || has_capacity)
                    && fixed_prefix(samples, profile, shapes, |series| {
                        series.iter().all(|s| {
                            let elapsed = s.duration_ms * (1.0 + 1e-12);
                            elapsed >= phase && (s.unit != "ms" || s.value <= elapsed)
                        })
                    })
            }
            Source::Services(rules) => {
                let shapes = rules.iter().filter_map(|&(key, unit, _, kind)| {
                    matches!(kind, contracts::Observation::Runtime).then_some((key, unit))
                });
                fixed_prefix(samples, profile, shapes, |series| {
                    let mut iterations = None;
                    series.iter().all(|s| {
                        contracts::runtime_sample(
                            result,
                            &s.metric_key,
                            s.value,
                            s.duration_ms,
                            &mut iterations,
                        )
                    })
                })
            }
            Source::Network => {
                let shapes = [
                    ("tcp_connect.mean", "ms"),
                    ("download.single", "Mbit/s"),
                    ("download.multi", "Mbit/s"),
                ];
                fixed_prefix(samples, profile, shapes.into_iter(), |_| true)
                    && super::network::matches_prefix(result, profile, samples)
            }
            Source::Storage | Source::Kernel(_) => true,
        };
    }
    let mut stream = Observations(samples.iter());
    stream.check(source, result, profile).is_some() && stream.0.len() == 0
}

/// Warm-ups are never evidence for starting a dependent phase.
pub(super) fn enough_successes(series: &[ModuleSampleEvent]) -> bool {
    series.iter().filter(|s| !s.warmup && s.value > 0.0).count() >= 3
}

/// Fixed schedules can stop at any observation. They cannot switch
/// series early or emit derived metrics as additional invocations.
fn fixed_prefix(
    samples: &[ModuleSampleEvent],
    profile: Profile,
    mut shapes: impl Iterator<Item = (&'static str, &'static str)>,
    valid: impl Fn(&[ModuleSampleEvent]) -> bool,
) -> bool {
    let (warm, measured, _) = schedule(profile);
    samples.chunks(warm + measured).all(|series| {
        let Some((key, unit)) = shapes.next() else {
            return false;
        };
        series.iter().enumerate().all(|(i, s)| {
            s.metric_key == key && s.unit == unit && s.rep as usize == i && s.warmup == (i < warm)
        }) && valid(series)
    })
}

struct Observations<'a>(std::slice::Iter<'a, ModuleSampleEvent>);

impl Observations<'_> {
    fn check(&mut self, source: Source, m: &ModuleResult, profile: Profile) -> Option<()> {
        let (warmups, measured, _) = schedule(profile);
        let count = warmups + measured;
        match source {
            Source::Kernel(_) | Source::Storage => {
                // This includes the complete adaptive batch. The QD1 read
                // and write invocations also yield derived p99 metrics.
                for metric in &m.metrics {
                    if matches!(
                        metric.key.as_str(),
                        "latency_read_4k.p99" | "latency_write_4k.p99"
                    ) {
                        continue;
                    }
                    for (i, sample) in metric.samples.iter().enumerate() {
                        self.point(&metric.key, &metric.unit, i, sample)?;
                    }
                }
            }
            Source::Web => self.web(m, count)?,
            Source::Network => self.network(m, count)?,
            Source::Services(rules) => {
                // The container-backed workloads do not use the repetition harness.
                for &(key, unit, _, kind) in rules {
                    if !matches!(kind, contracts::Observation::Runtime) {
                        continue;
                    }
                    if let Some(metric) = m.metric(key) {
                        (metric.samples.len() == count).then_some(())?;
                        for (i, sample) in metric.samples.iter().enumerate() {
                            self.point(key, unit, i, sample)?;
                        }
                    } else {
                        // A failed checksum or too few usable invocations can
                        // withhold a runtime metric after the complete stream
                        // was emitted. No second copy of these values exists.
                        contracts::withheld(m, key).then_some(())?;
                        let series = self.0.as_slice().get(..count)?;
                        if !contracts::can_disagree(m, key) && enough_successes(series) {
                            return None;
                        }
                        let mut iterations =
                            super::calibration::runtime_batch(m, key, profile)?.iterations;
                        for i in 0..count {
                            let s = self.header(key, unit, i, i < warmups)?;
                            contracts::runtime_sample(
                                m,
                                key,
                                s.value,
                                s.duration_ms,
                                &mut iterations,
                            )
                            .then_some(())?;
                        }
                    }
                }
            }
        }
        Some(())
    }

    // Events use the absolute position. MetricSample.rep restarts after
    // warm-up and is checked separately in the bundle's sampling contract.
    fn header(
        &mut self,
        key: &str,
        unit: &str,
        i: usize,
        warmup: bool,
    ) -> Option<&ModuleSampleEvent> {
        self.0.next().filter(|s| {
            s.metric_key == key && s.unit == unit && s.rep as usize == i && s.warmup == warmup
        })
    }

    fn point(&mut self, key: &str, unit: &str, i: usize, sample: &MetricSample) -> Option<()> {
        let event = self.header(key, unit, i, sample.warmup)?;
        (event.duration_ms == sample.duration_ms && event.value == sample.value).then_some(())
    }

    // Check even the series that could not support a published metric.
    fn web(&mut self, m: &ModuleResult, count: usize) -> Option<()> {
        let capacity = m.context.get("capacity_attempts")?;
        for (key, unit, factor) in SHAPES {
            let attempts = capacity.get(key)?.as_array()?;
            (attempts.len() == count).then_some(())?;
            self.http_series(key, unit, attempts, |row, n| {
                Some(n as f64 / row.get("seconds")?.as_f64()? * factor)
            })?;
        }
        let latency = m.context.get("latency_attempts")?.as_array()?;
        if latency.is_empty() {
            // No usable small-object capacity to set the offered load.
            return m.metric("latency.small_mean").is_none().then_some(());
        }
        (latency.len() == count).then_some(())?;
        self.http_series("latency.small_mean", "ms", latency, |row, n| {
            if n == 0 {
                Some(0.0)
            } else {
                Some(row.get("response_sum_ms")?.as_f64()? / n as f64)
            }
        })
    }

    fn http_series(
        &mut self,
        key: &str,
        unit: &str,
        attempts: &[Value],
        value: impl Fn(&Value, u64) -> Option<f64>,
    ) -> Option<()> {
        for (i, row) in attempts.iter().enumerate() {
            let event = self.header(key, unit, i, row.get("warmup")?.as_bool()?)?;
            (event.duration_ms == row.get("duration_ms")?.as_f64()?
                && event.value == value(row, row.get("completed")?.as_u64()?)?)
            .then_some(())?;
        }
        Some(())
    }

    fn network(&mut self, m: &ModuleResult, count: usize) -> Option<()> {
        let downloads = m.context.get("download_attempts")?.as_object()?;
        for (key, unit, series) in [
            ("tcp_connect.mean", "ms", m.context.get("latency_attempts")),
            (
                "download.single",
                "Mbit/s",
                downloads.get("download.single"),
            ),
            ("download.multi", "Mbit/s", downloads.get("download.multi")),
        ] {
            // Reaching the byte ceiling can skip a transfer before it starts.
            // The independent network evidence check reconstructs that budget.
            let Some(series) = series else {
                (key.starts_with("download.") && m.metric(key).is_none()).then_some(())?;
                continue;
            };
            let attempts = series.as_array()?;
            (attempts.len() == count).then_some(())?;
            for (i, row) in attempts.iter().enumerate() {
                let sample = MetricSample::deserialize(row.get("sample")?).ok()?;
                self.point(key, unit, i, &sample)?;
            }
        }
        Some(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::evidence::io_tests::result;
    use serde_json::json;

    fn direct_events(m: &ModuleResult) -> Vec<ModuleSampleEvent> {
        let mut events = Vec::new();
        for metric in m.metrics.iter().filter(|m| !m.tail_quantile) {
            for (rep, s) in metric.samples.iter().enumerate() {
                events.push(ModuleSampleEvent {
                    module: m.module.id.clone(),
                    metric_key: metric.key.clone(),
                    unit: metric.unit.clone(),
                    rep: rep as u32,
                    warmup: s.warmup,
                    value: s.value,
                    duration_ms: s.duration_ms,
                    module_progress: 0.5,
                });
            }
        }
        events
    }

    #[test]
    fn storage_prefixes_obey_order_queue_depth_and_one_batch_per_shape() {
        let mut m = crate::evidence::io_tests::storage_fixture(100);
        let events = direct_events(&m);
        assert_eq!(events.len(), 48);
        assert!(matches_attempt(&m, Profile::Quick, 1, &events));
        m.metrics.swap(0, 1);
        assert!(!matches_attempt(&m, Profile::Quick, 1, &direct_events(&m)));
        m.status = ModuleStatus::Failed;
        m.context.clear();
        m.metrics.clear();
        let accepts = |s: &[ModuleSampleEvent]| matches_attempt(&m, Profile::Quick, 1, s);
        assert_eq!(limit(&m, Profile::Quick), Some(48));
        for end in 0..=events.len() {
            assert!(accepts(&events[..end]), "prefix {end}");
        }
        for (index, value) in [
            (1, 20.0),   // two operations after a one-operation warm-up
            (6, 2410.0), // Quick reserves at most 240 MiB in this phase
            (18, 250.0), // 25 operations cannot fill 16 equal queues
            (42, 30.0),  // 100 ms / 30 ms is not an integer sync count
        ] {
            let mut altered = events[..=index].to_vec();
            altered[index].value = value;
            assert!(!accepts(&altered), "index {index}");
        }
        let mut extra = events.clone();
        extra.push(events[0].clone());
        assert!(!accepts(&extra));
    }

    #[test]
    fn interrupted_storage_obeys_the_original_sizing_policy() {
        let mut m = crate::evidence::io_tests::storage_v4();
        let mut events = direct_events(&m);
        assert!(matches_attempt(&m, Profile::Quick, 1, &events));
        m.status = ModuleStatus::Cancelled;
        m.metrics.clear();
        m.context.clear();
        // The guard switches at a projection of 25 requests. A
        // slightly smaller projection can still round up to 25.
        for i in [12, 24] {
            let original = events[i].value;
            for n in [1, 2, 24, 25, 26, 95, 99, 100, 101] {
                events[i].value = f64::from(n) * 10.0;
                m.module.version = "3.1.3".into();
                assert!(matches_attempt(&m, Profile::Quick, 1, &events[..=i]));
                m.module.version = "4.0.0".into();
                assert_eq!(
                    matches_attempt(&m, Profile::Quick, 1, &events[..=i]),
                    n <= 25 || n >= 100
                );
            }
            events[i].value = original;
        }
    }

    #[test]
    fn interrupted_kernels_retain_only_a_possible_prefix_and_constant_work() {
        for id in ["cpu.mixed", "memory.bandwidth"] {
            let mut m = crate::evidence::tests::quick_fixture(id);
            let events = direct_events(&m);
            assert!(matches_attempt(&m, Profile::Quick, 1, &events));
            m.metrics.swap(0, 1);
            assert!(!matches_attempt(&m, Profile::Quick, 1, &direct_events(&m)));
            m.metrics.clear();
            m.context.clear();
            m.status = ModuleStatus::Cancelled;
            let accepts = |s: &[ModuleSampleEvent]| matches_attempt(&m, Profile::Quick, 1, s);
            for end in 0..=events.len() {
                assert!(accepts(&events[..end]), "{id} prefix {end}");
            }
            for i in [0, 6, events.len() - 1] {
                let mut changed = events.clone();
                changed[i].value *= 2.0;
                assert!(!accepts(&changed), "{id} changed work {i}");
                changed[i].duration_ms *= 0.5;
                // The last memory series is latency, so halving time and
                // doubling its value quarters its dependent load count.
                assert_eq!(accepts(&changed), changed[i].unit != "ns");
            }
            let mut fractional = events[0].clone();
            fractional.value = 1000.0 / fractional.duration_ms / 1024.0;
            assert!(!accepts(&[fractional]));
            assert!(!accepts(&events[1..]));
            assert!(!accepts(&events[6..]));
        }
    }

    #[test]
    fn only_a_fixed_worker_plan_proves_the_per_worker_batch_after_cancellation() {
        for (id, version) in [
            ("cpu.mixed", "1.2.1"),
            ("cpu.mixed", "2.0.0"),
            ("cpu.mixed", "3.0.0"),
            ("cpu.mixed", "4.0.0"),
            ("memory.bandwidth", "3.1.2"),
        ] {
            let mut m = crate::evidence::tests::quick_fixture(id);
            let mut events = direct_events(&m);
            m.metrics.clear();
            m.context.clear();
            m.status = ModuleStatus::Cancelled;
            // Three aggregate iterations (or pages) across the workers.
            events[6].value = 3000.0 / events[6].duration_ms;
            if id == "memory.bandwidth" {
                events[6].value /= 256.0;
            }
            let accepts = |m: &ModuleResult, workers| {
                matches_attempt(m, Profile::Quick, workers, &events[..7])
            };
            assert!(accepts(&m, 2));
            m.module.version = version.into();
            assert!(!accepts(&m, 2));
            assert!(accepts(&m, 3));
        }
    }

    #[test]
    fn interrupted_series_can_extend_once_only_after_an_unstable_base() {
        let mut m = result("cpu.mixed", "1.2.1");
        m.status = ModuleStatus::Failed;
        let make = |rep: u32, elapsed: f64, multi: bool| ModuleSampleEvent {
            module: m.module.id.clone(),
            metric_key: if multi {
                "crypto_sha256.multi"
            } else {
                "crypto_sha256.single"
            }
            .into(),
            unit: "MiB/s".into(),
            rep,
            warmup: rep < 2,
            duration_ms: elapsed,
            value: 1000.0 / elapsed,
            module_progress: 0.05,
        };
        let accepts = |s: &[ModuleSampleEvent]| matches_attempt(&m, Profile::Standard, 1, s);
        let mut events: Vec<_> = (0..9).map(|rep| make(rep, 200.0, false)).collect();
        events.push(make(9, 200.0, false));
        assert!(!accepts(&events));
        events[9] = make(0, 200.0, true);
        assert!(accepts(&events));
        for (rep, event) in events.iter_mut().enumerate().take(9).skip(2) {
            *event = make(rep as u32, 100.0 * (rep - 1) as f64, false);
        }
        assert!(!accepts(&events));
        events.pop();
        for rep in 9..16 {
            events.push(make(rep, 200.0, false));
            assert!(accepts(&events));
        }
        events.push(make(16, 200.0, false));
        assert!(!accepts(&events));
        events[16] = make(0, 200.0, true);
        assert!(accepts(&events));
    }

    #[test]
    fn service_prefixes_keep_failed_invocations_but_cannot_skip_workloads() {
        for id in ["web.static", "node.runtime", "php.runtime"] {
            let mut m = crate::evidence::contract_tests::fixture(id);
            let mut events = direct_events(&m);
            m.status = ModuleStatus::Failed;
            m.context.clear();
            m.metrics.clear();
            let accepts = |s: &[ModuleSampleEvent]| matches_attempt(&m, Profile::Quick, 1, s);
            assert_eq!(limit(&m, Profile::Quick), Some(events.len()));
            for end in 0..=events.len() {
                assert!(accepts(&events[..end]), "{id} prefix {end}");
            }
            assert!(!accepts(&events[1..]));
            assert!(!accepts(&events[6..]));
            events[0].value = 0.0;
            assert!(accepts(&events));
            if id == "web.static" {
                events[1].duration_ms = 299.0;
            } else {
                events[1].value *= 2.0;
                assert!(!accepts(&events[..3]));
                events[1].value /= 2.0;
                events.last_mut().unwrap().value *= 8.0;
            }
            assert!(!accepts(&events));
            let mut container = result("database.cache", "2.2.0");
            container.status = ModuleStatus::Cancelled;
            assert_eq!(limit(&container, Profile::Quick), Some(0));
            assert!(!matches_attempt(
                &container,
                Profile::Quick,
                1,
                &events[..1]
            ));
        }
    }

    #[test]
    fn interrupted_async_reads_obey_the_per_invocation_operation_cap() {
        let mut m = crate::evidence::contract_tests::fixture("node.runtime");
        let mut events = direct_events(&m);
        events.truncate(25);
        assert_eq!(events[24].metric_key, "async.fileio");
        m.status = ModuleStatus::Cancelled;
        m.metrics.clear();
        m.context.clear();
        for version in ["2.0.0", "3.0.0", "3.0.1", "4.0.0", "4.0.1"] {
            m.module.version = version.into();
            events[24].duration_ms = 200.0;
            events[24].value = 40_960.0;
            assert!(matches_attempt(&m, Profile::Quick, 1, &events));
            events[24].value += 5.0;
            assert!(!matches_attempt(&m, Profile::Quick, 1, &events));
        }
        m.module.version = "1.0.1".into();
        assert!(matches_attempt(&m, Profile::Quick, 1, &events));
    }

    #[test]
    fn successful_checked_invocations_cannot_be_withheld_for_a_checksum_mismatch() {
        use darcbench_protocol::metrics::{Warning, WarningCode};
        for (id, keys) in [
            ("php.runtime", &["hash.password", "startup.cold"][..]),
            (
                "node.runtime",
                &["async.fileio", "module.load", "startup.cold"][..],
            ),
        ] {
            for &key in keys {
                let mut m = crate::evidence::contract_tests::fixture(id);
                let mut events = direct_events(&m);
                m.metrics.retain(|metric| metric.key != key);
                m.status = ModuleStatus::Degraded;
                m.warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    message: "withheld".into(),
                    metric_key: Some(key.into()),
                });
                for failed in [2, 3] {
                    for s in events
                        .iter_mut()
                        .filter(|s| s.metric_key == key && !s.warmup)
                        .take(failed)
                    {
                        s.value = 0.0;
                        s.duration_ms = 0.0;
                    }
                    assert_eq!(
                        matches_attempt(&m, Profile::Quick, 1, &events),
                        failed == 3,
                        "{id} {key}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_stopped_transfer_must_have_room_for_every_completed_payload() {
        let mut m = result("network.transfer", "4.0.1");
        m.status = ModuleStatus::Cancelled;
        let mut samples = Vec::new();
        for (key, unit, value) in [
            ("tcp_connect.mean", "ms", 1.0),
            ("download.single", "Mbit/s", 100.0),
            ("download.multi", "Mbit/s", 400.0),
        ] {
            for rep in 0..6 {
                samples.push(ModuleSampleEvent {
                    module: m.module.id.clone(),
                    metric_key: key.into(),
                    unit: unit.into(),
                    rep,
                    warmup: rep == 0,
                    duration_ms: 1000.0,
                    value,
                    module_progress: 0.1,
                });
            }
        }
        let accepts = |s: &[ModuleSampleEvent], bytes: u64| {
            let mut attempt = m.clone();
            attempt.context.insert(
                "transfer_partial".into(),
                json!({
                    "ceiling_bytes":512 << 20, "bytes_spent":bytes, "refused_status":null,
                }),
            );
            matches_attempt(&attempt, Profile::Quick, 1, s)
        };
        let payload = 8 << 20;
        let ample = 241 << 20;
        let buffer = 64 << 10;
        for end in 0..=samples.len() {
            // Preparation, each observed slot, and at most one further
            // invocation (including all four parallel connections).
            let next = end + 1;
            let requests =
                (next.saturating_sub(6).min(6) + 4 * next.saturating_sub(12).min(6)) as u64;
            let maximum = (1 + 2 * next.min(6) as u64) * buffer + requests * (payload + buffer);
            assert!(accepts(&samples[..end], maximum), "prefix {end}");
            assert!(!accepts(&samples[..end], maximum + 1), "prefix {end}");
        }
        assert!(!accepts(&samples[6..], ample));
        assert!(!accepts(&samples[..1], 14));
        assert!(!accepts(&samples[..7], payload));
        assert!(!accepts(&samples[..13], 9 * payload));
        assert!(accepts(&samples[..13], 10 * payload + 4096));
        let mut sparse = samples.clone();
        for s in &mut sparse[1..4] {
            s.value = 0.0;
        }
        assert!(accepts(&sparse[..6], 4096));
        assert!(!accepts(&sparse[..6], 13 * buffer + 1));
        assert!(!accepts(&sparse[..7], payload + 4096));
        sparse[1].value = 1.0;
        assert!(accepts(&sparse[..7], payload + 4096));
        samples[12].value = 0.0;
        assert!(accepts(&samples[..13], 6 * payload + 4096));
        samples[12].value = 1.0;
        assert!(!accepts(&samples, ample));
        samples[12].value = 100_000.0;
        assert!(!accepts(&samples, ample));
        samples[12].value = 400.0;
        samples[1].value = 1001.0;
        assert!(!accepts(&samples, ample));
    }

    #[test]
    fn stopped_latency_requires_three_measured_capacity_results() {
        let mut m = crate::evidence::contract_tests::fixture("web.static");
        let mut events = direct_events(&m);
        m.status = ModuleStatus::Cancelled;
        m.metrics.clear();
        m.context.clear();
        for s in &mut events[1..4] {
            s.value = 0.0;
        }
        assert!(matches_attempt(&m, Profile::Quick, 1, &events[..30]));
        assert!(!matches_attempt(&m, Profile::Quick, 1, &events[..31]));
        events[1].value = 100.0;
        assert!(matches_attempt(&m, Profile::Quick, 1, &events[..31]));
    }

    #[test]
    fn transfer_events_preserve_failures_and_stop_at_the_byte_ceiling() {
        // Isolate the stream projection from the separate endpoint, timing
        // and transfer budget checks. No external requests are needed.
        let mut m = result("network.transfer", "3.0.0");
        let mut events = Vec::new();
        let mut downloads = json!({});
        for (key, unit) in [
            ("tcp_connect.mean", "ms"),
            ("download.single", "Mbit/s"),
            ("download.multi", "Mbit/s"),
        ] {
            let mut rows = Vec::new();
            for rep in 0..6_u32 {
                let warmup = rep == 0;
                let value = if rep == 2 { 0.0 } else { 150.0 };
                rows.push(json!({"sample":{
                    "rep":rep.saturating_sub(1), "warmup":warmup,
                    "value":value, "duration_ms":200.0,
                }}));
                events.push(ModuleSampleEvent {
                    module: m.module.id.clone(),
                    metric_key: key.into(),
                    unit: unit.into(),
                    rep,
                    warmup,
                    value,
                    duration_ms: 200.0,
                    module_progress: 0.5,
                });
            }
            if unit == "ms" {
                m.context.insert("latency_attempts".into(), rows.into());
            } else {
                downloads[key] = rows.into();
            }
        }
        m.context.insert("download_attempts".into(), downloads);
        let replay = |m: &ModuleResult, events: &[ModuleSampleEvent]| {
            matches_attempt(m, Profile::Quick, 1, events)
        };
        assert!(replay(&m, &events));
        assert!(!replay(&m, &events[..12]));
        let downloads = m
            .context
            .get_mut("download_attempts")
            .unwrap()
            .as_object_mut()
            .unwrap();
        downloads.remove("download.multi");
        assert!(!replay(&m, &events));
        assert!(replay(&m, &events[..12]));
        m.context.get_mut("latency_attempts").unwrap()[2]["sample"]["value"] = json!(150.0);
        assert!(!replay(&m, &events[..12]));
    }
}
