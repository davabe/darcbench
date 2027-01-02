//! `database.oltp` - transactional database throughput and latency.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `read.tps` | tx/s | Select-only transactions: a cached CMS, a read replica, an API reading a hot table |
//! | `read.latency_mean` | ms | What a page waits on a read query, at a load the machine sustains |
//! | `read.latency_estimated_p95` | ms | The slow 5%, *estimated* - see the note below |
//! | `write.tps` | tx/s | Read-write transactions: checkout, publish, anything that commits |
//! | `write.latency_mean` | ms | Commit latency including WAL work on tmpfs |
//! | `write.latency_estimated_p95` | ms | The tail on the commit path, *estimated* |
//!
//! The two scheduled phases log per-transaction latency and lag on the
//! service's private tmpfs. Observed p50, p95 and p99 use nearest ranks.
//! The separate `estimated_p95` keys preserve the normal approximation
//! consumed by existing scoring models. Logging changes the measured work,
//! so comparisons across workload majors are invalid.
//!
//! # It never touches a database on this machine
//!
//! `docs/THREAT-MODEL.md` T-DB is absolute, and Phase 4's exit criterion is
//! that every database module *creates and destroys its own instance*. This
//! module has no configuration for a host, a port, a socket or a credential,
//! and no code path that could use one. It asks [`crate::container`] for a
//! sandboxed PostgreSQL and measures that, or it reports itself as **not
//! measured**.
//!
//! There is no fallback. Not "fall back to a local server if no container
//! runtime is available", not "use `PGHOST` if it is set". A `database.oltp`
//! that quietly measured the operator's production database - and, being
//! read-write, *wrote to it* - would be the worst thing this program could do.
//! The absence of that path is the mitigation; nothing here validates its way
//! to safety.
//!
//! # Why `pgbench`, and what that costs
//!
//! The measurement is taken by `pgbench`, which ships inside the official
//! PostgreSQL image, run through [`Sandbox::exec`]. Two alternatives were
//! considered and rejected:
//!
//! * **A database driver in this workspace.** `sqlx`, `postgres` and `mysql`
//!   are all pure Rust, so none of them breaks the single-static-binary rule.
//!   They are large, and more importantly they would make this module measure
//!   *that driver's* protocol implementation as much as the server. ADR-0011
//!   made the opposite call for `network.transfer` for the opposite reason -
//!   there, owning the connection *was* the measurement.
//! * **Writing the PostgreSQL wire protocol here.** Feasible - the simple
//!   query protocol is small - and it would put a few hundred lines of
//!   untested-against-a-real-server protocol code between the benchmark and
//!   the truth. `pgbench` is written by the people who write the server.
//!
//! What that costs is stated rather than buried: **the numbers include the
//! client.** `pgbench` runs in the same container as the server, so its CPU is
//! CPU the server did not get - the same disclosure `web.static` makes about
//! its in-process load generator, and for the same reason.
//!
//! # Coordinated omission, again
//!
//! `pgbench`'s default mode is closed-loop: each client sends a transaction,
//! waits for it, sends the next. That is the defect
//! `docs/adr/0012-load-generation.md` exists to prevent - offered load falls
//! when the server slows, so the queue that would form in production never
//! forms and the recorded latencies belong to a server that was politely never
//! overloaded.
//!
//! So the latency phases run with `--rate`, which makes `pgbench` schedule
//! transactions in advance and **measure each one from when it was due rather
//! than when it was sent** - the same correction, implemented by the same
//! people who implemented the server. The throughput phases run without it,
//! because the question there is "how many can this machine do", which is a
//! saturation question and has no schedule to slip against.
//!
//! # TPC naming discipline
//!
//! `pgbench`'s built-in workload is described by its own documentation as
//! *loosely based on* TPC-B. It is **not** TPC-B, this is **not** a TPC
//! result, and no number here may be compared to a published TPC figure.
//! `docs/COMPETITIVE-ANALYSIS.md` requires that discipline and the manifest
//! repeats it, because "TPC-B-like" in a marketing table is how an
//! unauditable number acquires an auditable name.
//!
//! # Durability is disclosed, never changed
//!
//! `fsync`, `synchronous_commit` and `wal_level` decide whether a commit
//! survives a power cut, and turning them off multiplies write throughput.
//! A benchmark that quietly did so would publish a number no production
//! system can reproduce.
//!
//! This module changes none of them. It runs the image's defaults - `fsync=on`,
//! `synchronous_commit=on` - and records what they were, so a result carries
//! the terms it was measured under. That the data directory is a tmpfs is
//! itself disclosed: the WAL is still written and still fsynced, but to RAM,
//! so these figures describe the *server and CPU* rather than the disk.
//! `storage.mixed` is where the disk is measured, and measuring it again here
//! would put the same device in two categories.

use std::time::Duration;

mod latency;
#[cfg(test)]
mod verification_tests;

use crate::registry::MetricSpec;
use darcbench_protocol::metrics::{Metric, Warning, WarningCode};
use darcbench_protocol::stats::Summary;
use darcbench_protocol::ModuleId;

use crate::container::{disclosure, ContainerError, Image, Runtime, Sandbox, POSTGRES_DATA_DIR};
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPolicy, SafetyClass,
};
use crate::runtime_exec::Output;

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "2.1.0";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "database.oltp";

struct PhaseMetrics {
    select_only: bool,
    label: &'static str,
    tps: MetricSpec,
    mean: MetricSpec,
    estimate: MetricSpec,
    observed: [MetricSpec; 3],
}

const PHASES: [PhaseMetrics; 2] = [
    PhaseMetrics {
        select_only: true,
        label: "Select-only",
        tps: MetricSpec::higher("read.tps", "tx/s"),
        mean: MetricSpec::lower("read.latency_mean", "ms"),
        estimate: MetricSpec::lower("read.latency_estimated_p95", "ms"),
        observed: [
            MetricSpec::lower("read.latency_p50", "ms"),
            MetricSpec::lower("read.latency_p95", "ms"),
            MetricSpec::lower("read.latency_p99", "ms"),
        ],
    },
    PhaseMetrics {
        select_only: false,
        label: "Read-write",
        tps: MetricSpec::higher("write.tps", "tx/s"),
        mean: MetricSpec::lower("write.latency_mean", "ms"),
        estimate: MetricSpec::lower("write.latency_estimated_p95", "ms"),
        observed: [
            MetricSpec::lower("write.latency_p50", "ms"),
            MetricSpec::lower("write.latency_p95", "ms"),
            MetricSpec::lower("write.latency_p99", "ms"),
        ],
    },
];

pub(crate) fn metric_specs() -> Vec<MetricSpec> {
    PHASES
        .iter()
        .flat_map(|p| [p.tps, p.mean, p.estimate].into_iter().chain(p.observed))
        .collect()
}

/// The allow-list key for the image this module needs.
pub(crate) const IMAGE_KEY: &str = "postgres";

/// Database and superuser the sandbox is created with.
///
/// The runtime generates a private password for this database. Its container has a
/// private loopback interface and publishes no host ports.
const DB_USER: &str = "darcbench";
const DB_NAME: &str = "darcbench";

/// Scale factor for the generated dataset.
///
/// `pgbench -s 10` builds roughly a million rows in `pgbench_accounts`, about
/// 150 MB. Two constraints meet here: it must not fit entirely in the server's
/// default shared buffers, or the read phase measures a hash lookup rather
/// than a database; and it must fit in the container's tmpfs and memory
/// ceiling, because the data directory is RAM.
///
/// Ten satisfies both with room to spare. A scale factor an operator could
/// choose would make two runs incomparable while looking like the same
/// benchmark, so there is not one.
const SCALE: u64 = 10;

/// Clients for the throughput phases.
const THROUGHPUT_CLIENTS: u64 = 8;

/// Clients for the latency phases.
///
/// Fewer, because the question is what a request waits when the machine is not
/// saturated, and more clients answer a different question.
const LATENCY_CLIENTS: u64 = 4;

/// Transactions per second the latency phases offer.
///
/// The offered rate stays fixed across systems. A small or contended
/// machine can fall behind even at this rate. Retain its schedule lag
/// and mark the result degraded when it exceeds the tolerance.
const LATENCY_RATE: u64 = 200;

/// Seconds each phase runs.
const PHASE_SECONDS: u64 = 20;

/// Mean schedule lag above which a latency phase describes the client.
///
/// `pgbench --rate` reports how far behind schedule it fell. Past this, the
/// transactions were issued late, so the latencies recorded after the backlog
/// began are not the latencies of the load the run claims to have offered -
/// the same reasoning, and the same conclusion, as
/// [`crate::loadgen::Saturation::ScheduleSlip`].
const LATENCY_LAG_TOLERANCE_MS: f64 = 5.0;

/// How long any one `pgbench` invocation may take before it is killed.
///
/// Generous against the phase length: the dataset build is the long pole and
/// it is not timed.
const EXEC_TIMEOUT: Duration = Duration::from_secs(300);

/// How long the dataset build may take.
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);

// ---------------------------------------------------------------------------
// Parsing pgbench
// ---------------------------------------------------------------------------

/// What one `pgbench` run reported.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub(crate) struct BenchResult {
    select_only: Option<bool>,
    scale: Option<u64>,
    simple_protocol: bool,
    clients: Option<u64>,
    threads: Option<u64>,
    max_tries: Option<u64>,
    duration_s: Option<u64>,
    truncated: bool,
    scheduled: bool,
    max_lag_ms: Option<f64>,
    pub(crate) tps: f64,
    pub(crate) latency_mean_ms: f64,
    pub(crate) latency_stddev_ms: Option<f64>,
    /// Mean time transactions spent waiting past their scheduled start.
    /// `None` when the run was unlimited or the lag was not usable.
    pub(crate) schedule_lag_ms: Option<f64>,
    pub(crate) transactions: u64,
    /// Only an explicit zero establishes that all transactions succeeded.
    pub(crate) failed: Option<u64>,
    /// How many clients gave up part-way, as distinct from how many
    /// transactions failed.
    ///
    /// They are different events and pgbench counts them separately: a failed
    /// transaction is one the server refused, and an aborted client is one
    /// that stopped issuing them at all. A phase that lost clients still
    /// prints a plausible `tps` — computed over the whole requested window,
    /// including the part after the clients were gone.
    pub(crate) aborted_clients: u64,
}

/// PostgreSQL 17 prints one summary for our single-script, timed workload.
/// Read each field only once from stdout. Diagnostics can invalidate the
/// measurement but cannot supply a missing counter.
fn parse_pgbench(stdout: &str, stderr: &str) -> BenchResult {
    let field = |prefix: &str| {
        let mut fields = stdout
            .lines()
            .filter_map(|line| line.trim().strip_prefix(prefix));
        let value = fields.next()?;
        fields.next().is_none().then(|| value.trim())
    };
    let failed = field("number of failed transactions:").and_then(|text| {
        let (count, percentage) = text.strip_suffix("%)")?.split_once(" (")?;
        let count = counter(count)?;
        let percentage = decimal(percentage)?;
        (percentage <= 100.0 && (count != 0 || percentage == 0.0)).then_some(count)
    });
    let lag = field("rate limit schedule lag:").and_then(|text| {
        let (mean, max) = text
            .strip_prefix("avg ")?
            .strip_suffix(") ms")?
            .split_once(" (max ")?;
        let (mean, max) = (decimal(mean)?, decimal(max)?);
        (mean <= max).then_some((mean, max))
    });
    let millis = |prefix| decimal(field(prefix)?.strip_suffix(" ms")?);
    BenchResult {
        select_only: match field("transaction type:") {
            Some("<builtin: select only>") => Some(true),
            Some("<builtin: TPC-B (sort of)>") => Some(false),
            _ => None,
        },
        scale: field("scaling factor:").and_then(counter),
        simple_protocol: field("query mode:") == Some("simple"),
        clients: field("number of clients:").and_then(counter),
        threads: field("number of threads:").and_then(counter),
        max_tries: field("maximum number of tries:").and_then(counter),
        duration_s: field("duration:").and_then(|s| counter(s.strip_suffix(" s")?)),
        truncated: stdout.contains("[darcbench: stdout truncated")
            || stderr.contains("[darcbench: stderr truncated"),
        scheduled: stdout
            .lines()
            .any(|s| s.trim_start().starts_with("rate limit schedule lag:")),
        max_lag_ms: lag.map(|(_, max)| max),
        // -T reports just the completed count. A fraction belongs to -t.
        transactions: field("number of transactions actually processed:")
            .and_then(counter)
            .unwrap_or(0),
        failed,
        tps: field("tps =")
            .and_then(|text| decimal(text.strip_suffix(" (without initial connection time)")?))
            .unwrap_or(0.0),
        latency_mean_ms: millis("latency average =").unwrap_or(0.0),
        latency_stddev_ms: millis("latency stddev ="),
        schedule_lag_ms: lag.map(|(mean, _)| mean),
        // Error lines from several clients can be interleaved. Keep matching
        // the stable fragment even if the client ID was split across lines.
        aborted_clients: stderr
            .lines()
            .chain(stdout.lines())
            .filter(|line| {
                line.contains("aborted in command")
                    || (line.contains("client ") && line.contains(" aborted"))
            })
            .count() as u64,
    }
}

// pgbench uses fixed-point decimal output. Parsing a numeric prefix could
// turn a damaged field such as `1e+ ms` into a valid measurement.
fn decimal(text: &str) -> Option<f64> {
    let (whole, fraction) = text.split_once('.')?;
    if !digits(whole) || !digits(fraction) {
        return None;
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn counter(text: &str) -> Option<u64> {
    if !digits(text) {
        return None;
    }
    text.parse().ok()
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

impl BenchResult {
    /// Whether this describes work that actually happened.
    ///
    /// A phase that processed no transactions is not a slow machine, it is a
    /// phase that did not run - and reporting a tps of zero for it would put a
    /// fabricated data point in a comparison. The same argument the checksum
    /// makes in the runtime modules.
    ///
    /// A phase that *lost clients* is refused for the harder version of the
    /// same reason. It does not look empty — it looks like a result. pgbench
    /// divides the transactions it completed by the window it was asked for,
    /// so a run whose backends were killed ten seconds into twenty reports
    /// roughly half the machine's real throughput as though it were the
    /// measurement. That is worse than a zero, which at least announces
    /// itself: this is a plausible number that is simply wrong, and the run
    /// that produced it published exactly that before this check existed.
    pub(crate) fn is_credible(&self) -> bool {
        self.transactions > 0
            && self.tps > 0.0
            && self.tps.is_finite()
            && self.aborted_clients == 0
            && self.failed == Some(0)
    }

    /// The same counters can describe a different experiment. Require
    /// pgbench's own description of the requested timed, single-script phase.
    fn matches_phase(&self, select_only: bool, limited: bool) -> bool {
        let clients = if limited {
            LATENCY_CLIENTS
        } else {
            THROUGHPUT_CLIENTS
        };
        self.is_credible()
            && !self.truncated
            && self.select_only == Some(select_only)
            && self.scale == Some(SCALE)
            && self.simple_protocol
            && self.clients == Some(clients)
            && self.threads == self.clients
            && self.max_tries == Some(1)
            && self.duration_s == Some(PHASE_SECONDS)
            && self.scheduled == limited
            && (!limited || self.latency_lag_ms().is_some())
    }

    /// A latency observation needs evidence that pgbench used its scheduler.
    /// Zero lag is a valid observation. A missing lag cannot establish that
    /// the offered rate was held.
    fn latency_lag_ms(&self) -> Option<f64> {
        self.schedule_lag_ms.filter(|_| {
            self.is_credible() && self.latency_mean_ms.is_finite() && self.latency_mean_ms > 0.0
        })
    }

    /// The 95th percentile, estimated from the mean and standard deviation.
    ///
    /// Kept for the existing scoring model. The logged, observed tail has
    /// a different key. A missing standard deviation yields no estimate.
    pub(crate) fn estimated_p95_ms(&self) -> Option<f64> {
        // 1.645 standard deviations is the 95th percentile of a normal.
        if !self.latency_mean_ms.is_finite() || self.latency_mean_ms <= 0.0 {
            return None;
        }
        self.latency_stddev_ms
            .filter(|stddev| stddev.is_finite() && *stddev >= 0.0)
            .map(|stddev| self.latency_mean_ms + 1.645 * stddev)
            .filter(|estimate| estimate.is_finite())
    }

    fn estimated_p95_metric(&self, spec: MetricSpec, label: &str) -> Option<Metric> {
        let p95 = self.estimated_p95_ms()?;
        Some(phase_metric(
            spec,
            format!("{label} latency, estimated 95th percentile"),
            p95,
            true,
        ))
    }
}

fn phase_metric(spec: MetricSpec, label: String, value: f64, tail_quantile: bool) -> Metric {
    Metric {
        key: spec.key.into(),
        label,
        unit: spec.unit.into(),
        direction: spec.direction,
        value,
        summary: single(value),
        samples: Vec::new(),
        outliers: Vec::new(),
        measures_dispersion: false,
        tail_quantile,
    }
}

fn log_prefix(select_only: bool) -> &'static str {
    if select_only {
        "darcbench-read"
    } else {
        "darcbench-write"
    }
}

fn new_output() -> ModuleOutput {
    let mut context = serde_json::Map::new();
    context.insert("workload_version".into(), VERSION.into());
    context.insert("latency_sampling".into(), latency::SAMPLING.into());
    context.insert("scale_factor".into(), SCALE.to_string().into());
    ModuleOutput {
        metrics: Vec::new(),
        warnings: Vec::new(),
        context,
    }
}

/// At most four numeric summaries. Keep them outside the success path so
/// cancellation or a cleanup error can still explain how far pgbench got.
/// Never copy child output, per-transaction logs or service configuration.
#[derive(Default)]
struct CompletedPhases(std::collections::BTreeMap<&'static str, BenchResult>);

impl CompletedPhases {
    fn remember(&mut self, key: &'static str, summary: BenchResult, output: &ModuleOutput) {
        // Admission already checked all counters and, for a scheduled phase,
        // reconciled the complete transaction log with the summary.
        if output.metric(key).is_some() {
            self.0.insert(key, summary);
        }
    }

    fn attach(self, error: ModuleError) -> ModuleError {
        if self.0.is_empty() {
            error
        } else {
            error.with_evidence("pgbench_partial", serde_json::json!(self.0))
        }
    }
}

impl PhaseMetrics {
    fn read_trace(&self, sandbox: &Sandbox<'_>) -> Result<latency::Trace, ModuleError> {
        // Each pgbench thread writes one file. Restrict collection to the
        // unique phase prefix and regular files at the top of this sandbox's
        // tmpfs. The runtime limits stdout to one MiB and marks truncation.
        let pattern = format!("{}.*", log_prefix(self.select_only));
        let files = sandbox
            .exec(
                &[
                    "find",
                    POSTGRES_DATA_DIR,
                    "-maxdepth",
                    "1",
                    "-type",
                    "f",
                    "-name",
                    &pattern,
                    "-exec",
                    "cat",
                    "--",
                    "{}",
                    "+",
                ],
                Duration::from_secs(30),
            )
            .map_err(not_measured)?;
        Ok(latency::Trace::parse(
            &files.stdout,
            files.succeeded() && files.stderr.trim().is_empty(),
        ))
    }

    fn record_throughput(&self, output: &mut ModuleOutput, result: &BenchResult) {
        let label = self.label;
        let key = self.tps.key;
        output
            .context
            .insert(format!("{key}.phase"), serde_json::json!(result));
        if !result.matches_phase(self.select_only, false) {
            output.warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                message: format!(
                    "The {label} throughput summary did not confirm the requested workload with all clients and zero failures. See {key}.phase for counters."
                ),
                metric_key: Some(key.into()),
            });
            return;
        }
        output.metrics.push(phase_metric(
            self.tps,
            format!("{label} transactions, throughput"),
            result.tps,
            false,
        ));
        output.context.insert(
            format!("{key}.note"),
            format!(
            "{} transactions in {PHASE_SECONDS}s across {THROUGHPUT_CLIENTS} clients, 0 failed.",
            result.transactions
        )
            .into(),
        );
    }

    fn record_latency(
        &self,
        output: &mut ModuleOutput,
        result: &BenchResult,
        trace: &latency::Trace,
    ) {
        let key = self.mean.key;
        let label = self.label;
        output.context.insert(
            format!("{key}.phase"),
            serde_json::json!({
                "summary":result, "offered_tps": LATENCY_RATE, "trace":trace,
            }),
        );
        let valid = result.matches_phase(self.select_only, true);
        let (true, Some(lag), Some(observed)) =
            (valid, result.latency_lag_ms(), trace.percentiles(result))
        else {
            output.warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                message: format!(
                    "The {label} latency summary and transaction log could not establish a complete phase. See {key}.phase."
                ),
                metric_key: Some(key.into()),
            });
            return;
        };
        if lag > LATENCY_LAG_TOLERANCE_MS {
            output.warnings.push(Warning {
                code: WarningCode::GeneratorSaturated,
                message: format!(
                    "The {label} phase ran {lag:.3} ms behind schedule on average, over the {LATENCY_LAG_TOLERANCE_MS} ms tolerance. Latencies include this backlog. The generator and server share CPU."
                ),
                metric_key: Some(key.into()),
            });
        }
        output.metrics.push(phase_metric(
            self.mean,
            format!("{label} latency, mean"),
            result.latency_mean_ms,
            false,
        ));
        output.context.insert(format!("{key}.note"),format!(
            "Offered {LATENCY_RATE} tx/s across {LATENCY_CLIENTS} clients. Latency starts at the scheduled time. Mean lag {lag:.3} ms."
        ).into());
        if let Some(estimate) = result.estimated_p95_metric(self.estimate, label) {
            output.metrics.push(estimate);
            output.context.insert(format!("{}.note", self.estimate.key),
                "ESTIMATED as mean + 1.645 times standard deviation. A normal approximation can miss the observed p95 in either direction.".into());
        }
        for ((spec, value), percentile) in self.observed.iter().zip(observed).zip([50, 95, 99]) {
            if let Some(value) = value {
                output.metrics.push(phase_metric(
                    *spec,
                    format!("{label} latency, observed p{percentile}"),
                    value,
                    percentile > 50,
                ));
            } else {
                output.warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "Only {} transactions for observed p{percentile}. At least {} are needed.",
                        result.transactions,
                        100 / (100 - percentile)
                    ),
                    metric_key: Some(spec.key.into()),
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The module
// ---------------------------------------------------------------------------

pub struct DatabaseOltp {
    manifest: ModuleManifest,
}

impl Default for DatabaseOltp {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseOltp {
    pub fn new() -> Self {
        // Justified `expect`: `MODULE_ID` is a compile-time constant whose
        // conformance to the `ModuleId` grammar is asserted by a unit test in
        // this file, so this cannot fail in a built binary. Matches the
        // precedent in `network_transfer` and `web_static`.
        #[allow(clippy::expect_used)]
        let id = ModuleId::new(MODULE_ID).expect("MODULE_ID is a valid module id");
        Self {
            manifest: ModuleManifest {
                id,
                version: VERSION.into(),
                title: "Transactional database".into(),
                purpose: "Measure transactional throughput and latency against a PostgreSQL \
                          instance this agent creates in a container and destroys when the \
                          module ends - never against a database already on this machine."
                    .into(),
                repetition_policy: RepetitionPolicy::Fixed,
                safety_class: SafetyClass::ProvisionsServices,
                dependencies: vec![
                    crate::container::LIMITS_REQUIREMENT.into(),
                    "Docker on /var/run/docker.sock or local Podman, with PostgreSQL preloaded by digest".into(),
                    // 1 GiB, and it really is resident: the data directory is a
                    // tmpfs, so the dataset is in RAM rather than on a disk the
                    // container merely has a limit against. An earlier "roughly
                    // 700 MB" here was an estimate of the service alone and did
                    // not count the data, which is the same mistake that had
                    // the container OOM-killed mid-phase.
                    "1 GiB of free memory for the sandboxed database, including its dataset, \
                     which is held in a tmpfs rather than on disk"
                        .into(),
                ],
                // The data directory is a tmpfs, so the database writes to RAM
                // and nothing reaches a host filesystem.
                max_bytes_written: 0,
                max_network_bytes: 0,
                cleanup: "The module removes its container, including on failure. After a crash or daemon outage, check the per-run label com.getdarc.darcbench.run and confirm the run has stopped before removing leftovers.".into(),
                validation: vec![
                    "A phase with failed transactions is withheld even if pgbench reports a positive rate.".into(),
                    "The pgbench summary must match the requested script, scale, clients, threads, duration and query mode.".into(),
                    "Every latency phase requires complete transaction logs matching its count, mean, population standard deviation and schedule lag. Use nearest ranks with at least 2, 20 and 100 observations for p50, p95 and p99.".into(),
                    "A latency phase whose schedule lag exceeded the tolerance is reported \
                     GeneratorSaturated and degrades the result: transactions issued late do not \
                     describe the load the phase claims to have offered."
                        .into(),
                    "A phase that processed no transactions is withheld rather than reported as \
                     a throughput of zero, which would read as a very slow machine instead of a \
                     phase that did not run."
                        .into(),
                    "An image that is not pinned to a digest is not run at all.".into(),
                    "A phase that lost clients part-way through is withheld. pgbench still \
                     reports a rate for one, computed over the whole window it was asked for \
                     including the part after the clients were gone, so the figure looks \
                     ordinary and is not a measurement of anything."
                        .into(),
                ],
                limitations: vec![
                    "The service counters include pgbench, setup and readiness. Memory peak covers the entire container lifetime.".into(),
                    "pgbench shares the container with PostgreSQL, so the client competes with the server for CPU time.".into(),
                    "The estimated p95 uses mean + 1.645 times standard deviation. The separate observed percentiles include scheduling delay. Transaction logging on tmpfs adds overhead.".into(),
                    "The data directory is a tmpfs. The WAL is written and fsynced, but to RAM, \
                     so these figures describe the server and the CPU rather than the disk. \
                     storage.mixed is where the disk is measured."
                        .into(),
                    "The workload is pgbench's built-in one, which its own documentation calls \
                     loosely based on TPC-B. This is not TPC-B, it is not a TPC result, and no \
                     figure here may be compared to a published TPC number."
                        .into(),
                    "MariaDB and MySQL are not measured. No open-model load tool ships in their \
                     official images, and a closed-loop one would report latencies of a server \
                     that was politely never overloaded."
                        .into(),
                    "Each metric is one phase and one figure, so no coefficient of variation is \
                     computed and stability_cv_bound is not enforced against these. On an \
                     oversubscribed host the throughput figures were observed to vary by more \
                     than a factor of two between runs; comparing single runs across machines \
                     of very different core counts should account for that."
                        .into(),
                ],
                comparability: vec![
                    "postgres_image".into(),
                    "postgres_version".into(),
                    "pgbench_version".into(),
                    "scale_factor".into(),
                    "fsync".into(),
                    "synchronous_commit".into(),
                    "wal_level".into(),
                    "data_directory_is_tmpfs".into(),
                    "latency_sampling".into(),
                    "sandbox".into(),
                ],
                stability_cv_bound: 0.15,
            },
        }
    }

    /// The `pgbench` argument vector for one phase.
    ///
    /// A pure function, for the same reason `container::run_args` is one: it is
    /// what decides whether the measurement is open-model or closed, and that
    /// is testable without a database.
    pub(crate) fn phase_args<'a>(
        &self,
        select_only: bool,
        clients: &'a str,
        seconds: &'a str,
        rate: Option<&'a str>,
    ) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "pgbench".into(),
            "-U".into(),
            DB_USER.into(),
            "-h".into(),
            // The container's own loopback, not the host's. `pgbench` and the
            // server are in the same network namespace.
            "127.0.0.1".into(),
            "-c".into(),
            clients.into(),
            // One thread per client. Fewer would make pgbench's own scheduler
            // the bottleneck at the rates below, which would be measured as
            // the database being slow.
            "-j".into(),
            clients.into(),
            "-T".into(),
            seconds.into(),
            // Keep the per-command report. PostgreSQL 17 reports transaction
            // standard deviation for our rate-limited phases via --rate.
            "-r".into(),
            // No `--progress`. Periodic progress lines are off by default, and
            // asking for them off explicitly with `--progress 0` is not the way
            // to say so: pgbench rejects it outright with
            // `-P/--progress must be in range 1..2147483647`.
            //
            // That is what it did, on every phase of every run, and the module
            // reported four withheld metrics and two warnings rather than four
            // numbers. It could not have been found without a real database:
            // the argument vector is *correct* by inspection, it just is not
            // one pgbench accepts.
        ];
        if select_only {
            // `-S`: the select-only variant. Read-write is the default.
            args.push("-S".into());
        }
        if let Some(rate) = rate {
            // The open model. Without this pgbench is closed-loop, offered
            // load falls when the server slows, and the recorded latencies
            // belong to a server that was politely never overloaded.
            args.push("--rate".into());
            args.push(rate.into());
            args.push("-l".into());
            args.push("--log-prefix".into());
            args.push(format!("{POSTGRES_DATA_DIR}/{}", log_prefix(select_only)));
        }
        args.push(DB_NAME.into());
        args
    }
}

impl BenchmarkModule for DatabaseOltp {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    /// pgbench and the server both run in a container this process did not
    /// fork, so none of their CPU can be attributed to this run.
    fn workload_runs_outside_this_process(&self) -> bool {
        true
    }

    /// The sandbox's ceiling, because a container's memory is the host's.
    ///
    /// Preflight sums this across the selected modules and shows the operator
    /// the total before anything starts. A module that provisions a service
    /// and declared zero here would be telling the operator that a gigabyte of
    /// their machine was free to take - and the dataset lives in a tmpfs, so
    /// this really is resident memory rather than a limit that is rarely
    /// approached.
    fn estimated_peak_memory_bytes(&self, _params: &ModuleParams) -> u64 {
        crate::container::sandbox_memory_budget_bytes()
    }

    fn estimated_duration_s(&self, _params: &ModuleParams) -> u64 {
        // Four measured phases plus the dataset build and container start.
        // Not derived from `params`: the phases are fixed-duration on purpose,
        // because a repetition count that varied with the profile would make
        // two runs of the same machine incomparable.
        4 * PHASE_SECONDS + 120
    }

    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        let image = Image::from_allow_list(IMAGE_KEY).ok_or_else(|| {
            ModuleError::Precondition(format!(
                "`{IMAGE_KEY}` is not on the container image allow-list, so this module has \
                 nothing it is permitted to run."
            ))
        })?;

        // Checked before a runtime is even looked for, so the operator gets
        // the actionable reason rather than "no container runtime" on a
        // machine that has one.
        // Resolved here, before a container runtime is even looked for, so an
        // operator on a machine that *has* Docker gets the actionable reason
        // rather than a misleading "no container runtime". `Sandbox::launch`
        // resolves it again; that is the check that actually gates the daemon,
        // and this one exists to make the failure legible.
        image.reference().map_err(not_measured)?;

        let runtime =
            Runtime::for_run(reporter, params.scratch_dir.as_deref()).map_err(not_measured)?;
        runtime.ensure_image_present(image).map_err(not_measured)?;
        runtime.probe_limits(image)?;

        // Leave durability at the pinned image defaults.
        let env = vec![
            format!("POSTGRES_USER={DB_USER}"),
            format!("POSTGRES_DB={DB_NAME}"),
        ];
        let sandbox = Sandbox::launch(&runtime, image, runtime.id(), &env).map_err(not_measured)?;

        let mut completed = CompletedPhases::default();
        let outcome = self
            .measure(&sandbox, &mut completed)
            .and_then(|mut output| {
                sandbox.record_resources(IMAGE_KEY, &mut output)?;
                Ok(output)
            });
        drop(sandbox);
        runtime
            .finish(outcome)
            .map_err(|error| completed.attach(error))
    }
}

impl DatabaseOltp {
    /// Everything after the container is up. Split out so the container's
    /// lifetime is visible in one place in [`BenchmarkModule::run`].
    fn measure(
        &self,
        sandbox: &Sandbox<'_>,
        completed: &mut CompletedPhases,
    ) -> Result<ModuleOutput, ModuleError> {
        let build = sandbox
            .exec(
                &[
                    "pgbench",
                    "-i",
                    "-q",
                    "-s",
                    &SCALE.to_string(),
                    "-U",
                    DB_USER,
                    "-h",
                    "127.0.0.1",
                    DB_NAME,
                ],
                BUILD_TIMEOUT,
            )
            .map_err(not_measured)?;
        check_pgbench(None, &build)?;

        let mut output = self.phases(
            completed,
            |key, args| self.run_phase(sandbox, key, args),
            |phase| phase.read_trace(sandbox),
        )?;

        let context = &mut output.context;
        context.extend(self.disclosure(sandbox));
        // The digest, not just the version. Two runs of the same server version
        // from two different images are not the same measurement, and this key
        // was declared in `comparability` and recorded nowhere.
        context.insert(
            "postgres_image".to_string(),
            serde_json::Value::String(
                Image::from_allow_list(IMAGE_KEY)
                    .and_then(|image| image.reference().ok())
                    .unwrap_or("unknown")
                    .to_string(),
            ),
        );
        context.insert(
            "image_fetched_during_this_run".to_string(),
            serde_json::Value::Bool(false),
        );
        Ok(output)
    }

    fn phases(
        &self,
        completed: &mut CompletedPhases,
        mut run: impl FnMut(&'static str, &[String]) -> Result<BenchResult, ModuleError>,
        mut read_trace: impl FnMut(&PhaseMetrics) -> Result<latency::Trace, ModuleError>,
    ) -> Result<ModuleOutput, ModuleError> {
        let seconds = PHASE_SECONDS.to_string();
        let mut output = new_output();
        for phase in &PHASES {
            let args = self.phase_args(
                phase.select_only,
                &THROUGHPUT_CLIENTS.to_string(),
                &seconds,
                None,
            );
            let result = run(phase.tps.key, &args)?;
            phase.record_throughput(&mut output, &result);
            completed.remember(phase.tps.key, result, &output);
        }
        for phase in &PHASES {
            let args = self.phase_args(
                phase.select_only,
                &LATENCY_CLIENTS.to_string(),
                &seconds,
                Some(&LATENCY_RATE.to_string()),
            );
            let result = run(phase.mean.key, &args)?;
            let trace = read_trace(phase)?;
            phase.record_latency(&mut output, &result, &trace);
            completed.remember(phase.mean.key, result, &output);
        }
        Ok(output)
    }

    fn run_phase(
        &self,
        sandbox: &Sandbox<'_>,
        key: &'static str,
        args: &[String],
    ) -> Result<BenchResult, ModuleError> {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = sandbox
            .exec(&borrowed, EXEC_TIMEOUT)
            .map_err(not_measured)?;
        check_pgbench(Some(key), &output)?;
        Ok(parse_pgbench(&output.stdout, &output.stderr))
    }

    /// Everything the bundle must disclose about what was measured.
    ///
    /// The methodology requires it and the manifest's `comparability` list
    /// names each key: two results taken under different durability settings,
    /// scale factors or PostgreSQL versions are not comparable, and the
    /// comparison layer can only refuse if it is told.
    fn disclosure(&self, sandbox: &Sandbox<'_>) -> serde_json::Map<String, serde_json::Value> {
        let ask = |key: &str, argv: &[&str]| -> String {
            sandbox
                .exec(argv, Duration::from_secs(30))
                .ok()
                .and_then(|output| disclosure::postgres(key, &output).map(str::to_owned))
                .unwrap_or_else(|| "unknown".to_string())
        };
        let setting = |name: &str| -> String {
            let sql = format!("SHOW {name};");
            ask(
                name,
                &[
                    "psql",
                    "-U",
                    DB_USER,
                    "-h",
                    "127.0.0.1",
                    "-tAc",
                    &sql,
                    DB_NAME,
                ],
            )
        };

        let mut context = serde_json::Map::new();
        for (key, value) in [
            ("postgres_version".to_string(), setting("server_version")),
            (
                "pgbench_version".to_string(),
                ask("pgbench", &["pgbench", "--version"]),
            ),
            // The three settings that decide whether a commit survives a power
            // cut. Recorded, never changed.
            ("fsync".to_string(), setting("fsync")),
            (
                "synchronous_commit".to_string(),
                setting("synchronous_commit"),
            ),
            ("wal_level".to_string(), setting("wal_level")),
            ("shared_buffers".to_string(), setting("shared_buffers")),
            (
                "data_directory_is_tmpfs".to_string(),
                "yes - the WAL is written and fsynced, but to RAM. These figures describe the \
                 server and the CPU rather than the disk; storage.mixed is where the disk is \
                 measured, and measuring it again here would put the same device in two \
                 categories."
                    .to_string(),
            ),
            (
                "workload".to_string(),
                "pgbench's built-in workload, which its own documentation calls loosely based on \
                 TPC-B. This is not TPC-B, it is not a TPC result, and no figure here may be \
                 compared to a published TPC number."
                    .to_string(),
            ),
            (
                "client_shares_the_container".to_string(),
                "yes - pgbench runs beside the server and competes with it for CPU time."
                    .to_string(),
            ),
        ] {
            context.insert(key, serde_json::Value::String(value));
        }
        context
    }
}

/// Turns a container failure into a precondition failure.
///
/// Every one of them is "this module was not measured", never "measure
/// something else instead". The distinction is the whole of T-DB: there is no
/// value of any container error for which pointing at a database on this
/// machine would be the right response.
fn not_measured(error: ContainerError) -> ModuleError {
    error.into()
}

/// A [`Summary`] for a figure that has exactly one observation.
///
/// A phase yields one estimate per metric. The transaction population
/// belongs in the signed context, separate from repeated phase samples.
fn single(value: f64) -> Summary {
    Summary {
        n: 1,
        min: value,
        max: value,
        mean: value,
        median: value,
        stddev: 0.0,
        // `None`, not zero. A coefficient of variation of zero claims the
        // measurement was perfectly stable; `None` says it was measured once.
        cv: None,
        // One observation has no distribution, so it has no spread of any
        // kind - the same reason `cv` is `None` rather than zero.
        mad: None,
        ci95: None,
    }
}

/// Never quote database paths, queries, client output or runtime text in a
/// signed error. A full data directory can abort all clients and still print
/// a zero failed-transaction count. Stop before parsing that partial summary.
fn check_pgbench(key: Option<&'static str>, output: &Output) -> Result<(), ModuleError> {
    let no_space = output.stderr.lines().any(|line| {
        line.starts_with("pgbench: error:") && line.ends_with(": No space left on device")
    });
    if output.succeeded() && !no_space {
        return Ok(());
    }
    let stage = key.unwrap_or("dataset setup");
    let status = output
        .status
        .map_or_else(|| "no exit code".to_string(), |code| format!("exit {code}"));
    let detail = if no_space {
        " pgbench reported no space left on device."
    } else {
        ""
    };
    let message = format!("pgbench stopped during {stage} ({status}).{detail}");
    Err(if key.is_some() {
        ModuleError::Workload(message)
    } else {
        ModuleError::Precondition(message)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_module_id_is_valid() {
        assert!(ModuleId::new(MODULE_ID).is_ok());
    }

    #[test]
    fn the_module_declares_that_it_provisions_services() {
        // The safety layer decides whether running this is acceptable from the
        // manifest, so a module that provisions a database and did not say so
        // would bypass every check built on that.
        let module = DatabaseOltp::new();
        assert_eq!(
            module.manifest().safety_class,
            SafetyClass::ProvisionsServices
        );
        assert_eq!(module.manifest().max_bytes_written, 0);
        assert_eq!(module.manifest().max_network_bytes, 0);
    }

    #[test]
    fn the_latency_phases_are_rate_limited_and_the_throughput_phases_are_not() {
        // The single most important property in this file. Without `--rate`
        // pgbench is closed-loop: offered load falls when the server slows, so
        // the queue that would form in production never forms and the recorded
        // latencies belong to a server that was politely never overloaded.
        let module = DatabaseOltp::new();

        let latency = module.phase_args(true, "4", "20", Some("200"));
        let at = latency
            .iter()
            .position(|a| a == "--rate")
            .expect("no --rate");
        assert_eq!(latency[at + 1], "200");
        for (read, name) in [(true, "darcbench-read"), (false, "darcbench-write")] {
            let args = module.phase_args(read, "4", "20", Some("200"));
            assert!(args.iter().any(|a| a == "-l"));
            let prefix = args.iter().position(|a| a == "--log-prefix").unwrap();
            assert_eq!(args[prefix + 1], format!("{POSTGRES_DATA_DIR}/{name}"));
        }

        let throughput = module.phase_args(true, "8", "20", None);
        assert!(
            !throughput
                .iter()
                .any(|a| matches!(a.as_str(), "--rate" | "--log-prefix" | "-l")),
            "the throughput phase must saturate: {throughput:?}"
        );
    }

    #[test]
    fn the_read_phase_is_select_only_and_the_write_phase_is_not() {
        let module = DatabaseOltp::new();
        assert!(module
            .phase_args(true, "8", "20", None)
            .iter()
            .any(|a| a == "-S"));
        assert!(!module
            .phase_args(false, "8", "20", None)
            .iter()
            .any(|a| a == "-S"));
    }

    #[test]
    fn a_phase_that_lost_its_clients_is_refused_rather_than_published() {
        // Verbatim from a run where the container hit its memory ceiling
        // part-way through the write phase. Note what pgbench still reports:
        // a transaction count, zero *failed* transactions, and a tps computed
        // over the full twenty seconds it was asked for. Nothing in the
        // summary block says the measurement is void; the only evidence is on
        // stderr, and the run that published 2589 tx/s from this had every
        // number in the summary looking reasonable.
        let stderr = "\
pgbench: error: client 7 aborted in command 10 (SQL) of script 0; perhaps the backend died while processing
pgbench: error: client 0 aborted in command 10 (SQL) of script 0; perhaps the backend died while processing
";
        let stdout = "\
number of transactions actually processed: 26178
number of failed transactions: 0 (0.000%)
latency average = 3.089 ms
tps = 2589.225000 (without initial connection time)
";
        let result = parse_pgbench(stdout, stderr);
        assert_eq!(result.transactions, 26178);
        assert_eq!(result.failed, Some(0), "pgbench counts these separately");
        assert_eq!(result.aborted_clients, 2);
        assert!(
            !result.is_credible(),
            "a phase whose clients died reported a plausible rate and must still be refused"
        );

        // And the ordinary case is untouched: a clean phase stays credible.
        let clean = parse_pgbench(
            "number of transactions actually processed: 66559\n\
             number of failed transactions: 0 (0.000%)\n\
             tps = 3325.411547 (without initial connection time)\n",
            "starting vacuum...end.\n",
        );
        assert_eq!(clean.aborted_clients, 0);
        assert!(clean.is_credible());
    }

    #[test]
    fn client_abort_diagnostics_override_an_otherwise_complete_summary() {
        for diagnostic in [
            "pgbench: error: client 0 aborted while receiving the transaction status",
            "pgbench: error: client 1 aborted: end of script reached without completing the last transaction",
            "aborted in command 10 (SQL) of script 0",
        ] {
            let result = parse_pgbench(SAMPLE, diagnostic);
            assert!(!result.is_credible());
            assert!(result.latency_lag_ms().is_none());
            assert!(!parse_pgbench(&format!("{SAMPLE}{diagnostic}"), "").is_credible());
        }
    }

    #[test]
    fn no_phase_asks_pgbench_for_a_progress_interval_it_refuses() {
        // `--progress 0` reads as "no progress reports" and is not: pgbench
        // exits with `-P/--progress must be in range 1..2147483647` before it
        // runs a single transaction. Every phase of every run failed this way,
        // and because each phase withholds rather than fabricates, the visible
        // symptom was a module that returned no metrics at all.
        //
        // Off is the default, so the fix is the absence of the flag - which is
        // a thing only a test can hold in place, since there is no longer any
        // code to read.
        for args in [
            DatabaseOltp::new().phase_args(true, "8", "20", None),
            DatabaseOltp::new().phase_args(false, "4", "20", Some("200")),
        ] {
            for forbidden in ["-P", "--progress"] {
                assert!(
                    !args.iter().any(|a| a == forbidden),
                    "`{forbidden}` is back and pgbench will refuse the phase: {args:?}"
                );
            }
        }
    }

    #[test]
    fn no_phase_can_reach_a_database_outside_its_container() {
        // T-DB, at the level of the argument vector. `pgbench` runs inside the
        // container and is told to connect to the container's own loopback;
        // there is no host, socket or credential a caller could influence,
        // because none of these values comes from a caller.
        let module = DatabaseOltp::new();
        for args in [
            module.phase_args(true, "8", "20", None),
            module.phase_args(false, "4", "20", Some("200")),
        ] {
            let host = args.iter().position(|a| a == "-h").expect("no host");
            assert_eq!(args[host + 1], "127.0.0.1");
            assert_eq!(args.last().unwrap(), DB_NAME);
            // Nothing that could redirect the connection elsewhere.
            for forbidden in ["-p", "--host", "--port", "-f", "--file"] {
                assert!(
                    !args.iter().any(|a| a == forbidden),
                    "`{forbidden}` reached the argument vector: {args:?}"
                );
            }
        }
    }

    #[test]
    fn durability_settings_are_disclosed_and_never_set() {
        // A benchmark that turned fsync off would publish a number no
        // production system can reproduce. The manifest has to name them so
        // the comparison layer can refuse rather than mislead.
        let manifest = DatabaseOltp::new().manifest().clone();
        for key in ["fsync", "synchronous_commit"] {
            assert!(
                manifest.comparability.contains(&key.to_string()),
                "{key} is not declared as a comparability key"
            );
        }
        // And no phase argument sets one.
        let module = DatabaseOltp::new();
        let args = module.phase_args(false, "8", "20", None).join(" ");
        assert!(!args.contains("fsync"));
        assert!(!args.contains("synchronous_commit"));
    }

    const SAMPLE: &str = "\
transaction type: <builtin: TPC-B (sort of)>
scaling factor: 10
query mode: simple
number of clients: 8
number of threads: 8
duration: 20 s
number of transactions actually processed: 24680
number of failed transactions: 0 (0.000%)
latency average = 6.482 ms
latency stddev = 3.117 ms
rate limit schedule lag: avg 0.812 (max 41.203) ms
initial connection time = 12.345 ms
tps = 1234.567890 (without initial connection time)
";

    #[test]
    fn timed_summaries_must_describe_the_requested_phase() {
        let read = SAMPLE
            .replace("TPC-B (sort of)", "select only")
            .replace("number of clients: 8", "number of clients: 4")
            .replace("number of threads: 8", "number of threads: 4")
            .replace("duration:", "maximum number of tries: 1\nduration:");
        let parsed = parse_pgbench(&read, "");
        assert!(parsed.matches_phase(true, true));
        assert_eq!(parsed.max_lag_ms, Some(41.203));
        assert!(!parsed.matches_phase(false, true));
        assert!(!parsed.matches_phase(true, false));
        for (field, replacement) in [
            (
                "transaction type: <builtin: select only>",
                "transaction type: custom",
            ),
            ("scaling factor: 10", "scaling factor: 1"),
            ("query mode: simple", "query mode: extended"),
            ("number of clients: 4", "number of clients: 3"),
            ("number of threads: 4", "number of threads: 2"),
            ("maximum number of tries: 1", "maximum number of tries: 5"),
            ("duration: 20 s", "duration: 2 s"),
        ] {
            for damaged in [
                read.replace(field, replacement),
                read.replace(field, ""),
                format!("{read}{field}\n"),
            ] {
                assert!(
                    !parse_pgbench(&damaged, "").matches_phase(true, true),
                    "{field}"
                );
            }
        }
        assert!(!parse_pgbench(&read, "[darcbench: stderr truncated]").matches_phase(true, true));
        let throughput = SAMPLE
            .lines()
            .filter(|line| !line.starts_with("rate limit schedule lag:"))
            .chain(["maximum number of tries: 1"])
            .collect::<Vec<_>>()
            .join("\n");
        assert!(parse_pgbench(&throughput, "").matches_phase(false, false));
        assert!(!parse_pgbench(&throughput, "").matches_phase(false, true));
    }

    #[test]
    fn a_pgbench_summary_is_read_field_by_field() {
        let result = parse_pgbench(SAMPLE, "");
        assert_eq!(result.tps, 1234.567890);
        assert_eq!(result.latency_mean_ms, 6.482);
        assert_eq!(result.latency_stddev_ms, Some(3.117));
        assert_eq!(result.schedule_lag_ms, Some(0.812));
        assert_eq!(result.transactions, 24680);
        assert_eq!(result.failed, Some(0));
        assert_eq!(result.latency_lag_ms(), Some(0.812));
        assert!(result.is_credible());
    }

    #[test]
    fn failed_transactions_never_earn_a_throughput_or_latency_result() {
        for count in ["1", "-1", "+0", "unknown"] {
            let summary = SAMPLE.replace(
                "failed transactions: 0",
                &format!("failed transactions: {count}"),
            );
            let result = parse_pgbench(&summary, "");
            assert!(!result.is_credible());
            assert!(result.latency_lag_ms().is_none());
        }
    }

    #[test]
    fn a_summary_that_says_nothing_is_not_credible() {
        // A parse that found nothing produces a zero, and a zero tps reads as
        // a very slow machine rather than as a phase that did not run.
        let empty = parse_pgbench("", "could not connect to server\n");
        assert_eq!(empty, BenchResult::default());
        assert!(!empty.is_credible());
        // And a phase that ran but committed nothing is equally not a result.
        let none = parse_pgbench(&SAMPLE.replace("processed: 24680", "processed: 0"), "");
        assert!(!none.is_credible());
    }

    #[test]
    fn only_unambiguous_timed_phase_counters_are_credible() {
        let failures = "number of failed transactions: 0 (0.000%)";
        let missing = SAMPLE.replace(failures, "");
        assert!(!parse_pgbench(&missing, failures).is_credible());
        for extra in [
            "number of failed transactions: 1 (0.004%)",
            failures,
            "number of transactions actually processed: 24680",
            "tps = 1234.567890 (without initial connection time)",
        ] {
            for summary in [format!("{extra}\n{SAMPLE}"), format!("{SAMPLE}{extra}")] {
                let result = parse_pgbench(&summary, "");
                assert!(!result.is_credible(), "{extra}");
                assert!(result.latency_lag_ms().is_none());
            }
        }
        for (original, damaged) in [
            (failures, ""),
            (failures, "number of failed transactions: 0 (1.000%)"),
            (failures, "number of failed transactions: 0 ("),
            ("24680", "12340/24680"),
            ("24680", "24680/24680"),
            ("1234.567890", "1234e+"),
            ("1234.567890", "1234."),
            ("1234.567890", "NaN"),
            (
                "without initial connection time",
                "including reconnection times",
            ),
        ] {
            let result = parse_pgbench(&SAMPLE.replace(original, damaged), "");
            assert!(!result.is_credible(), "{damaged}");
        }
    }

    #[test]
    fn rate_limited_phases_require_a_complete_and_unique_schedule_lag() {
        let lag = "rate limit schedule lag: avg 0.812 (max 41.203) ms";
        let missing = SAMPLE.replace(lag, "");
        assert!(parse_pgbench(&missing, lag).latency_lag_ms().is_none());
        for replacement in [
            "",
            "rate limit schedule lag: avg 0.812",
            "rate limit schedule lag: avg -0.200 (max 5.000) ms",
            "rate limit schedule lag: avg NaN (max 5.000) ms",
            "rate limit schedule lag: avg 2.000 (max 1.000) ms",
            "rate limit schedule lag: avg 2.000 (max inf) ms",
            "rate limit schedule lag: avg 1.000 (max 5.000) us",
        ] {
            let result = parse_pgbench(&SAMPLE.replace(lag, replacement), "");
            assert!(result.latency_lag_ms().is_none(), "{replacement}");
        }
        for extra in [lag, "latency average = 2.500 ms"] {
            let result = parse_pgbench(&format!("{SAMPLE}{extra}"), "");
            assert!(result.latency_lag_ms().is_none(), "{extra}");
        }
        for (text, expected) in [("0.000", 0.0), ("5.001", 5.001)] {
            let result = parse_pgbench(&SAMPLE.replace("0.812", text), "");
            assert_eq!(result.latency_lag_ms(), Some(expected));
        }
    }

    #[test]
    fn an_unlimited_run_reports_no_schedule_lag_rather_than_zero() {
        // Zero lag and no lag mean different things: one is a schedule that
        // was held, the other is no schedule at all.
        let unlimited = SAMPLE
            .replace("rate limit schedule lag: avg 0.812 (max 41.203) ms\n", "")
            .replace("latency stddev = 3.117 ms\n", "");
        let result = parse_pgbench(&unlimited, "starting vacuum...end.\n");
        assert!(result.is_credible());
        assert_eq!(result.schedule_lag_ms, None);
        assert_eq!(result.latency_lag_ms(), None);
    }

    #[test]
    fn an_estimated_p95_is_absent_rather_than_invented_without_a_stddev() {
        let result = parse_pgbench(SAMPLE, "");
        assert_eq!(result.estimated_p95_ms(), Some(6.482 + 1.645 * 3.117));
        let result = parse_pgbench(&SAMPLE.replace("latency stddev = 3.117 ms\n", ""), "");
        assert_eq!(result.latency_lag_ms(), Some(0.812));
        assert_eq!(
            result.estimated_p95_ms(),
            None,
            "a p95 without a spread would pretend the distribution had none"
        );
    }

    #[test]
    fn estimated_p95_is_identified_and_invalid_moments_are_withheld() {
        let mut result = parse_pgbench(SAMPLE, "");
        let metric = result
            .estimated_p95_metric(PHASES[0].estimate, "Select-only")
            .unwrap();
        assert_eq!(metric.key, "read.latency_estimated_p95");
        assert!(metric.tail_quantile);
        assert!(metric.label.contains("estimated"));
        assert_eq!(metric.value, 6.482 + 1.645 * 3.117);
        for bad in [f64::NAN, f64::INFINITY, -1.0, f64::MAX] {
            result.latency_stddev_ms = Some(bad);
            assert!(result.estimated_p95_ms().is_none());
        }
        result.latency_stddev_ms = Some(0.0);
        for bad in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
            result.latency_mean_ms = bad;
            assert!(result.estimated_p95_ms().is_none());
        }
    }

    #[test]
    fn the_manifest_explains_recovery_after_a_crash() {
        let manifest = DatabaseOltp::new().manifest().clone();
        assert!(manifest.cleanup.contains("including on failure"));
        assert!(
            manifest.cleanup.contains("label"),
            "the crash path is what the label exists for and the manifest should say so"
        );
    }

    #[test]
    fn tpc_naming_discipline_is_stated_wherever_the_workload_is_named() {
        // pgbench's own banner says "TPC-B (sort of)". A bundle that repeated
        // that without qualification is how an unauditable number acquires an
        // auditable name.
        let module = DatabaseOltp::new();
        let manifest = module.manifest();
        assert!(!manifest.title.contains("TPC"));
        assert!(!manifest.purpose.contains("TPC"));
        // And where it *is* named, the qualification travels with it.
        let named: Vec<&String> = manifest
            .limitations
            .iter()
            .filter(|note| note.contains("TPC"))
            .collect();
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].contains("is not TPC-B"), "{}", named[0]);
        // The disclosure is built against a live sandbox, so the constant text
        // is asserted here instead.
        assert!(SAMPLE.contains("TPC-B (sort of)"), "the premise changed");
    }
}
