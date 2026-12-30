//! A single metric from a checked recording. The CLI and the saved
//! dashboard use the same projection. No free-form labels, context, paths,
//! command lines, warning text or inventory are needed to explain a median.

use darcbench_protocol::{
    metrics::ModuleStatus, stats::outlier_indices, Direction, Metric, ModuleId, ResultState, RunId,
    RunState,
};
use darcbench_report::measurement::format_series;
use darcbench_report::{AuthenticatedBundle, RepetitionRole};
use serde::Serialize;
use std::io::{self, BufRead, Write};

// Well above the built-in schedules. Refuse unexpected historical series
// as a whole rather than presenting a truncated distribution.
const LIMIT: usize = 512;

#[derive(Clone, Debug)]
pub(crate) struct Selection {
    module: ModuleId,
    metric: String,
}

impl Selection {
    pub(crate) fn new(module: &str, key: &str) -> Option<Self> {
        if !(1..=96).contains(&key.len())
            || !key.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            return None;
        }
        Some(Self {
            module: ModuleId::new(module).ok()?,
            metric: key.to_owned(),
        })
    }
}

impl std::str::FromStr for Selection {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.split_once('/')
            .and_then(|(module, key)| Self::new(module, key))
            .ok_or("use an exact MODULE/METRIC, for example cpu.mixed/integer_sort.multi")
    }
}

#[derive(Debug, Serialize)]
struct Observation {
    rep: u32,
    role: RepetitionRole,
    value: f64,
    duration_ms: f64,
    mad_flag: bool,
    median_without: Option<f64>,
}

#[derive(Serialize)]
pub(crate) struct Series<'a> {
    schema: &'static str,
    run_id: &'a RunId,
    bundle_digest: String,
    events: usize,
    state: RunState,
    local_verdict: ResultState,
    module: &'a ModuleId,
    module_status: ModuleStatus,
    cycle: u32,
    metric: &'a str,
    unit: &'a str,
    direction: Direction,
    median: f64,
    n: usize,
    summary_only: bool,
    samples: Vec<Observation>,
}

#[derive(Debug)]
pub(crate) enum Error {
    Recording,
    Changed,
    Missing,
    Unsupported,
}

impl Error {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::Recording => "Cannot reproduce this recording. Check the bundle and event log.",
            Self::Changed => "The recording has changed. Reopen the saved result.",
            Self::Missing => "No unique completed measurement for this module, metric and cycle.",
            Self::Unsupported => "Cannot display this series intact. Inspect the original bundle.",
        }
    }
}

pub(crate) fn read<'a>(
    b: &'a AuthenticatedBundle,
    events: impl BufRead,
    selection: &Selection,
    cycle: u32,
    expected_digest: Option<&str>,
) -> Result<Series<'a>, Error> {
    let (check, log) = b.verify_recording(events);
    let log = log.map_err(|_| Error::Recording)?;
    if check.evidence.is_err()
        || check.score_card != Some(Ok(()))
        || check.recomputation_matched != Some(true)
    {
        return Err(Error::Recording);
    }
    if expected_digest.is_some_and(|d| d != log.bundle_digest) {
        return Err(Error::Changed);
    }

    let mut results = b.modules.iter().filter(|m| {
        m.module.id == selection.module
            && m.cycle == cycle
            && matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
    });
    let module = results.next().ok_or(Error::Missing)?;
    let mut metrics = module.metrics.iter().filter(|m| m.key == selection.metric);
    let metric = metrics.next().ok_or(Error::Missing)?;
    if results.next().is_some() || metrics.next().is_some() {
        return Err(Error::Missing);
    }
    // A legacy unit can be arbitrary text. Keep terminal and JSON equally
    // bounded, including when a stranger signed the recording.
    if metric.unit.is_empty()
        || metric.unit.len() > 32
        || !metric.unit.bytes().all(|c| c.is_ascii_graphic())
    {
        return Err(Error::Unsupported);
    }
    let samples = observations(module.module.id.as_str(), metric)?;
    Ok(Series {
        schema: "darcbench.samples/1",
        run_id: &b.run.run_id,
        bundle_digest: log.bundle_digest,
        events: log.events,
        state: b.run.state,
        local_verdict: check.verdict.state,
        module: &module.module.id,
        module_status: module.status,
        cycle,
        metric: &metric.key,
        unit: &metric.unit,
        direction: metric.direction,
        median: metric.value,
        n: metric.summary.n,
        summary_only: samples.is_empty(),
        samples,
    })
}

fn observations(id: &str, metric: &Metric) -> Result<Vec<Observation>, Error> {
    if metric.samples.len() > LIMIT {
        return Err(Error::Unsupported);
    }
    let mut rows = Vec::with_capacity(metric.samples.len());
    let mut indexed = Vec::new();
    for (index, sample) in metric.samples.iter().enumerate() {
        let role = RepetitionRole::of(id, sample);
        if role == RepetitionRole::Measured {
            indexed.push((index, sample.value));
        }
        rows.push(Observation {
            rep: sample.rep,
            role,
            value: sample.value,
            duration_ms: sample.duration_ms,
            mad_flag: false,
            median_without: None,
        });
    }
    if rows.is_empty() {
        return Ok(rows);
    }
    if indexed.len() != metric.summary.n {
        return Err(Error::Recording);
    }
    // Historical CPU bundles used two different index origins. Apply
    // the published MAD screen directly to the contributing values.
    let values = indexed.iter().map(|(_, v)| *v).collect::<Vec<_>>();
    for flag in outlier_indices(&values, 3.5) {
        rows[indexed[flag].0].mad_flag = true;
    }
    // For each omission, move a middle rank one place to the right
    // exactly when it is at or beyond the omitted rank. Sort only once.
    let n = indexed.len();
    if n > 1 {
        indexed.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
        for (rank, &(original, _)) in indexed.iter().enumerate() {
            let at = |k: usize| indexed[k + usize::from(k >= rank)].1;
            rows[original].median_without = Some(at((n - 2) / 2).midpoint(at((n - 1) / 2)));
        }
    }
    Ok(rows)
}

impl Series<'_> {
    pub(crate) fn print(&self, out: &mut impl Write, json: bool) -> io::Result<i32> {
        let invalid =
            self.state != RunState::Completed || self.local_verdict == ResultState::Invalid;
        let code = if invalid { 3 } else { 0 };
        if json {
            crate::write_json_line(out, self, false)?;
            return Ok(code);
        }
        writeln!(
            out,
            "Run        {}  {:?}  {:?}",
            self.run_id, self.state, self.local_verdict
        )?;
        writeln!(
            out,
            "Checked    signature, {} events and score card",
            self.events
        )?;
        if invalid {
            writeln!(
                out,
                "Interrupted or invalid run. Readings are for diagnosis only."
            )?;
        }
        writeln!(
            out,
            "Series     {}/{}   Cycle {}   {:?}",
            self.module, self.metric, self.cycle, self.module_status
        )?;
        let values = std::iter::once(self.median)
            .chain(self.samples.iter().map(|s| s.value))
            .chain(
                self.samples
                    .iter()
                    .map(|s| s.median_without.unwrap_or(f64::NAN)),
            )
            .collect::<Vec<_>>();
        let formatted = format_series(&values);
        writeln!(
            out,
            "Median     {} {}   n = {}",
            formatted[0], self.unit, self.n
        )?;
        if self.summary_only {
            writeln!(
                out,
                "Summary only. No individual repetitions were retained."
            )?;
            return Ok(code);
        }
        let (values, without) = formatted[1..].split_at(self.samples.len());
        let durations = format_series(
            &self
                .samples
                .iter()
                .map(|s| s.duration_ms)
                .collect::<Vec<_>>(),
        );
        let width = |texts: &[String], label: &str| {
            texts.iter().map(String::len).fold(label.len(), usize::max)
        };
        let value_width = width(values, "Value");
        let duration_width = width(&durations, "Duration (ms)");
        let omitted_width = width(without, "Median if omitted");
        let rep_width = self
            .samples
            .iter()
            .map(|r| r.rep.to_string().len())
            .fold(3, usize::max);
        let split = rep_width + 12 + value_width + duration_width + omitted_width + 8 > 80;
        let mut line =
            |rep: &str, role: &str, value: &str, ms: &str, omit: &str| -> io::Result<()> {
                write!(
                    out,
                    "{rep:>rep_width$}  {role:<12}  {value:>value_width$}  {ms:>duration_width$}"
                )?;
                if split {
                    writeln!(out, "\n     {omit:>omitted_width$}")
                } else {
                    writeln!(out, "  {omit:>omitted_width$}")
                }
            };
        line("Rep", "Role", "Value", "Duration (ms)", "Median if omitted")?;
        for (i, row) in self.samples.iter().enumerate() {
            let role = match row.role {
                RepetitionRole::Warmup => "warmup",
                RepetitionRole::Unsuccessful => "unsuccessful",
                RepetitionRole::Measured if row.mad_flag => "measured*",
                RepetitionRole::Measured => "measured",
            };
            let omitted = if row.median_without.is_some() {
                &without[i]
            } else {
                "-"
            };
            line(
                &row.rep.to_string(),
                role,
                &values[i],
                &durations[i],
                omitted,
            )?;
        }
        writeln!(out, "Only measured rows count. * MAD flag, still included.")?;
        writeln!(
            out,
            "Each omission changes only this diagnostic calculation."
        )?;
        Ok(code)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use darcbench_protocol::{stats::summarize, MetricSample};

    fn series(values: &[f64]) -> Metric {
        let summary = summarize(values).unwrap();
        Metric {
            samples: values
                .iter()
                .enumerate()
                .map(|(index, &value)| MetricSample {
                    rep: index as u32,
                    duration_ms: 0.125,
                    warmup: false,
                    value,
                })
                .collect(),
            key: "example.multi".into(),
            unit: "ops/s".into(),
            label: "example".into(),
            value: summary.median,
            summary,
            direction: Direction::HigherIsBetter,
            measures_dispersion: false,
            tail_quantile: false,
            outliers: vec![],
        }
    }

    #[test]
    fn one_omission_matches_direct_recalculation_in_original_order_with_ties() {
        for n in (1..=48).chain([LIMIT]) {
            let values = (0..n)
                .map(|i| ((i * 71 + n * 17) % 23) as f64 / 4.)
                .collect::<Vec<_>>();
            let metric = series(&values);
            let rows = observations("storage.mixed", &metric).unwrap();
            assert_eq!(rows.len(), n);
            for (i, row) in rows.iter().enumerate() {
                let mut reduced = values.clone();
                assert_eq!(row.value, reduced.remove(i));
                assert_eq!(row.role, RepetitionRole::Measured);
                assert_eq!(row.rep, i as u32);
                assert_eq!(row.median_without, summarize(&reduced).map(|s| s.median));
            }
        }
    }

    #[test]
    fn an_outlier_is_retained_and_failed_attempts_preserve_positions() {
        let mut metric = series(&[99., 1., 2., 3., 4.]);
        // Early bundles stored positions before mapping back to all samples.
        metric.outliers = vec![0];
        metric.samples.insert(
            0,
            MetricSample {
                warmup: true,
                rep: 0,
                value: 1000.,
                duration_ms: 0.5,
            },
        );
        metric.samples.insert(
            2,
            MetricSample {
                warmup: false,
                rep: 1,
                value: 0.,
                duration_ms: 1.,
            },
        );
        for id in [
            "network.transfer",
            "web.static",
            "node.runtime",
            "php.runtime",
        ] {
            let rows = observations(id, &metric).unwrap();
            assert_eq!(rows.len(), 7);
            assert_eq!(rows[0].role, RepetitionRole::Warmup);
            assert_eq!(rows[2].role, RepetitionRole::Unsuccessful);
            assert_eq!(rows[2].duration_ms, 1.);
            assert!(rows[0].median_without.is_none() && rows[2].median_without.is_none());
            assert_eq!(rows[1].median_without, Some(2.5));
            assert_eq!(rows[3].median_without, Some(3.5));
            assert!(rows[1].mad_flag);
            assert_eq!(rows.iter().filter(|s| s.mad_flag).count(), 1);
        }
        // A zero from an ordinary metric must contribute to its own count.
        assert!(observations("storage.mixed", &metric).is_err());
    }

    #[test]
    fn refuse_an_oversized_series_and_never_invent_repetitions_from_a_summary() {
        let mut metric = series(&vec![1.; LIMIT + 1]);
        assert!(matches!(
            observations("cpu.mixed", &metric),
            Err(Error::Unsupported)
        ));
        metric.samples.clear();
        assert!(observations("network.transfer", &metric)
            .unwrap()
            .is_empty());
    }
}
