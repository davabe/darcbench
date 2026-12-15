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
    schedule,
};

#[derive(Clone, Copy)]
enum Source {
    Direct,
    Storage,
    Web,
    Network,
    Services(&'static [contracts::Rule]),
}

fn source(m: &ModuleResult) -> Option<Source> {
    Some(match (m.module.id.as_str(), m.module.version.as_str()) {
        ("cpu.mixed", "1.1.1" | "1.1.2" | "1.2.0" | "1.2.1")
        | ("memory.bandwidth", "3.0.0" | "3.0.1" | "3.1.0" | "3.1.1" | "3.1.2") => Source::Direct,
        ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1") => Source::Storage,
        ("web.static", "2.0.0" | "2.0.1" | "2.1.0" | "2.1.1") => Source::Web,
        ("network.transfer", "3.0.0" | "4.0.0") => Source::Network,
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
        _ if interrupted(m) => return None,
        Source::Direct => m.metrics.iter().map(|metric| metric.samples.len()).sum(),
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

pub(crate) fn matches_attempt(
    result: &ModuleResult,
    profile: Profile,
    samples: &[ModuleSampleEvent],
) -> bool {
    let Some(source) = source(result) else {
        // Unknown versions have no frozen stream contract.
        return true;
    };
    if matches!(source, Source::Storage) && !storage::matches_prefix(samples, profile) {
        return false;
    }
    if interrupted(result) {
        // An interrupted invocation need not publish a metric or its plan.
        return true;
    }
    let mut stream = Observations(samples.iter());
    stream.check(source, result, profile).is_some() && stream.0.len() == 0
}

struct Observations<'a>(std::slice::Iter<'a, ModuleSampleEvent>);

impl Observations<'_> {
    fn check(&mut self, source: Source, m: &ModuleResult, profile: Profile) -> Option<()> {
        let (warmups, measured, _) = schedule(profile);
        let count = warmups + measured;
        match source {
            Source::Direct | Source::Storage => {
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
                        for i in 0..count {
                            self.header(key, unit, i, i < warmups)?;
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
        assert!(matches_attempt(&m, Profile::Quick, &events));
        m.metrics.swap(0, 1);
        assert!(!matches_attempt(&m, Profile::Quick, &direct_events(&m)));
        m.status = ModuleStatus::Failed;
        m.context.clear();
        m.metrics.clear();
        let accepts = |s: &[ModuleSampleEvent]| matches_attempt(&m, Profile::Quick, s);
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
            matches_attempt(m, Profile::Quick, events)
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
