//! `database.cache` - in-memory key-value throughput.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `get.throughput` | ops/s | Cache reads: a session lookup, a rendered fragment, a rate-limit counter |
//! | `set.throughput` | ops/s | Cache writes: updating a page fragment or stored session |
//! | `incr.throughput` | ops/s | Read-modify-write on counters distributed across the key space |
//! | `pipelined.throughput` | ops/s | The same GETs sixteen at a time - what batching is worth on this machine |
//! | `roundtrip.unloaded_mean` | ms | Round-trip on an otherwise idle server: the floor under every cache hit |
//! | `roundtrip.unloaded_max` | ms | The worst round-trip observed while idle - scheduler and allocator jitter |
//!
//! The pinned client runs 50 closed-loop connections inside the service
//! container. Its rate covers the client and the server. It cannot establish
//! the saturation point, tail latency at a fixed arrival rate or the cost of
//! an application round trip. Each isolated phase also requires independent
//! command accounting from the server.
//!
//! A final five-second PING probe samples the otherwise unloaded service.
//! Its integer millisecond clock can report zero on fast systems. The report
//! retains that observation and discloses the lost resolution.
//!
//! `appendonly` and `save` decide whether the dataset survives a restart, and
//! turning them off raises write throughput. The image's defaults are used and
//! recorded, for the same reason `database.oltp` records `fsync`: a benchmark
//! that quietly disabled durability publishes a number no production system can
//! reproduce.
//!
//! The data directory is a tmpfs. Any RDB snapshots go to memory.

use darcbench_protocol::cache::{
    rate_fits_clock, CacheTrace, LatencyProbe, OperationCounts, ProbeWindow, RateWindow,
};
use std::time::{Duration, Instant};

use crate::registry::MetricSpec;
use darcbench_protocol::metrics::{Metric, Warning, WarningCode};
use darcbench_protocol::stats::Summary;
use darcbench_protocol::ModuleId;

use crate::container::{ContainerError, Image, Runtime, Sandbox};
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPolicy, SafetyClass,
};

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "2.2.0";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "database.cache";

const ROUNDTRIP_MEAN: MetricSpec = MetricSpec::lower("roundtrip.unloaded_mean", "ms");
const ROUNDTRIP_MAX: MetricSpec = MetricSpec::lower("roundtrip.unloaded_max", "ms");

impl Shape {
    const fn metric(&self) -> MetricSpec {
        MetricSpec::higher(self.key, "ops/s")
    }
}

pub(crate) fn metric_specs() -> Vec<MetricSpec> {
    SHAPES
        .iter()
        .map(Shape::metric)
        .chain([ROUNDTRIP_MEAN, ROUNDTRIP_MAX])
        .collect()
}

/// The allow-list key for the image this module needs.
pub(crate) const IMAGE_KEY: &str = "valkey";

/// Concurrent clients.
///
/// Fifty is `redis-benchmark`'s own default and is enough to keep a
/// single-threaded event loop busy on any machine this runs on. More would
/// measure how well the *client* multiplexes, which is not the question.
const CLIENTS: &str = "50";

/// Requests per measured command.
///
/// A hundred thousand: long enough that connection setup and the first
/// allocation are a rounding error, short enough that the whole module fits in
/// the time budget its manifest declares. A duration-based bound would make two
/// machines do different amounts of work, which is fine for a rate and not fine
/// for the key-space behaviour below.
const REQUESTS: u64 = 100_000;

/// Distinct keys the workload touches.
///
/// Without this, `redis-benchmark` hammers a single key - which measures one
/// hash bucket and a CPU cache line rather than a data structure. Ten thousand
/// keys at the value size below is a few megabytes: comfortably resident, which
/// is correct, because a cache that has started swapping is not a cache.
const KEYSPACE: &str = "10000";

/// Value size in bytes.
///
/// Small on purpose. A cache workload is dominated by round-trips and command
/// dispatch, not by copying; a large value would turn this into a memory
/// bandwidth measurement, which `memory.bandwidth` already makes directly and
/// scores under Memory. Measuring it again here would count the same silicon in
/// two categories.
const VALUE_BYTES: &str = "64";

/// Depth of the pipelined phase.
///
/// Sixteen. The point is the *difference* from the unpipelined phases: it is
/// how much of a cache's cost is syscalls and round-trips rather than the data
/// structure, which is the single most actionable thing an operator can learn
/// here - it is the difference between "buy a faster machine" and "batch your
/// calls".
const PIPELINE: &str = "16";

/// Duration of the unloaded latency probe in seconds.
const LATENCY_SECONDS: &str = "5";

/// How long any one measurement may take before it is killed.
const EXEC_TIMEOUT: Duration = Duration::from_secs(180);

// Valkey's built-in GET substitutes twelve decimal digits for __rand_int__.
// The 1.x plan issued GET on an empty server. Seed every possible key and
// read it back before taking the first counter snapshot. Keep this script
// fixed and run it only through the disposable container's own client.
const PRELOAD: &str = r#"local n = tonumber(ARGV[1])
local value = string.rep('v', tonumber(ARGV[2]))
if redis.call('DBSIZE') ~= 0 then return -1 end
for i = 0, n - 1 do
    redis.call('SET', string.format('key:%012d', i), value)
end
for i = 0, n - 1 do
    if redis.call('GET', string.format('key:%012d', i)) ~= value then return -1 end
end
return redis.call('DBSIZE')"#;
const PRELOAD_ARGS: &[&str] = &[
    "redis-cli",
    "-h",
    "127.0.0.1",
    "--raw",
    "EVAL",
    PRELOAD,
    "0",
    KEYSPACE,
    VALUE_BYTES,
];
const STATS_ARGS: &[&str] = &[
    "redis-cli",
    "-h",
    "127.0.0.1",
    "--raw",
    "INFO",
    "stats",
    "commandstats",
];

/// INFO never discloses application values. Keep only the counters needed
/// to check the isolated workload. Valkey omits commands with no calls.
fn counters(stats: &str) -> Result<OperationCounts, ModuleError> {
    fn unique<'a>(
        mut values: impl Iterator<Item = &'a str>,
    ) -> Result<Option<&'a str>, ModuleError> {
        let first = values.next();
        if values.next().is_some() {
            return Err(ModuleError::Workload("Duplicate Valkey counter".into()));
        }
        Ok(first)
    }
    let invalid = || ModuleError::Workload("Missing or invalid Valkey counter".into());
    let row = |name: &str| {
        unique(stats.lines().filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == name).then_some(value)
        }))
    };
    let count = |name: &str| {
        row(name)?
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(invalid)
    };
    let mut rejected = 0u64;
    let mut failed = 0u64;
    let mut calls = |name: &str| -> Result<u64, ModuleError> {
        let Some(fields) = row(name)? else {
            return Ok(0);
        };
        let field = |key: &str| {
            unique(fields.split(',').filter_map(|part| {
                let (k, value) = part.split_once('=')?;
                (k == key).then_some(value)
            }))?
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(invalid)
        };
        rejected = rejected
            .checked_add(field("rejected_calls")?)
            .ok_or_else(invalid)?;
        failed = failed
            .checked_add(field("failed_calls")?)
            .ok_or_else(invalid)?;
        field("calls")
    };
    Ok(OperationCounts {
        hits: count("keyspace_hits")?,
        misses: count("keyspace_misses")?,
        get: calls("cmdstat_get")?,
        set: calls("cmdstat_set")?,
        incr: calls("cmdstat_incr")?,
        rejected,
        failed,
    })
}

/// The client can only establish a rate. Confirm which commands actually
/// reached the server using the server's own monotonic counters.
fn verify_delta(
    before: OperationCounts,
    after: OperationCounts,
    shape: &Shape,
) -> Result<(), ModuleError> {
    for (command, old, new) in [
        ("get", before.get, after.get),
        ("set", before.set, after.set),
        ("incr", before.incr, after.incr),
    ] {
        let expected = if shape.command == command {
            REQUESTS
        } else {
            0
        };
        if new.checked_sub(old) != Some(expected) {
            return Err(ModuleError::Workload(format!(
                "Unexpected Valkey {command} count for {} (expected {expected}, before {old}, after {new})", shape.key
            )));
        }
    }
    let hits = after.hits.checked_sub(before.hits);
    let misses = after.misses.checked_sub(before.misses);
    if after.rejected != before.rejected
        || after.failed != before.failed
        || hits.is_none()
        || misses.is_none()
        || (shape.command == "get" && (hits != Some(REQUESTS) || misses != Some(0)))
    {
        return Err(ModuleError::Workload(format!(
            "Valkey counters decreased, reported command errors or failed to confirm all hits for {}", shape.key
        )));
    }
    Ok(())
}
// ---------------------------------------------------------------------------
// Parsing redis-benchmark
// ---------------------------------------------------------------------------

/// One command's result from `redis-benchmark --csv`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CommandResult {
    pub(crate) name: String,
    pub(crate) ops_per_second: f64,
}

/// Reads the CSV `redis-benchmark` prints.
///
/// The format has grown columns across versions - modern builds emit
/// `"test","rps","avg_latency_ms",...` with a header row, older ones emit
/// `"GET","123456.78"` with none. Only the first two fields are read, because
/// they are the two that have never moved, and the latency columns are
/// deliberately ignored: see the module documentation for why a closed-loop
/// percentile is not published here.
///
/// A header row is recognised and skipped by its literal first field rather
/// than by position, so a future version that adds a row before it does not
/// silently turn the header into a result.
pub(crate) fn parse_csv(output: &str) -> Vec<CommandResult> {
    let mut results = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(',').map(|field| field.trim().trim_matches('"'));
        let Some(name) = fields.next() else {
            continue;
        };
        if name.eq_ignore_ascii_case("test") {
            continue;
        }
        let Some(rps) = fields.next().and_then(|value| value.parse::<f64>().ok()) else {
            // A line that is not a result row - a warning, a blank, a banner.
            // Skipped rather than counted as zero, which would read as a
            // command the server could not perform at all.
            continue;
        };
        if rps.is_finite() && rps > 0.0 {
            results.push(CommandResult {
                name: name.to_string(),
                ops_per_second: rps,
            });
        }
    }
    results
}

/// Reads whichever of `redis-cli --latency`'s two output formats arrived.
///
/// # There are two, and this program only ever sees the second
///
/// Attached to a terminal the tool redraws one line in place and prints
/// `min: 0, max: 3, avg: 0.09 (1234 samples)`. Attached to a pipe it prints
/// neither the labels nor the redraw — just `0 2 0.23 471`, once, on exit.
///
/// Every invocation from this module goes through [`Sandbox::exec`], which
/// captures stdout, so the labelled format is the one it will *never* get.
/// This parser was written against it anyway, and the result was a probe that
/// returned zero samples on every run on every machine — found by driving the
/// module against a real daemon, because there is no way to find it without
/// one. A fixture written from the documentation agrees with a parser written
/// from the documentation.
///
/// Parse sample counts as integers in both formats. Converting a float to an
/// integer would silently truncate a fractional count or saturate on overflow.
pub(crate) fn parse_latency(output: &str) -> LatencyProbe {
    // A terminal may redraw a line with a carriage return. Use the last
    // complete line and require all four fields, including the sample count.
    output
        .rsplit(['\r', '\n'])
        .find_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let (min, max, mean, count) = match fields.as_slice() {
                [min, max, mean, count] => (*min, *max, *mean, *count),
                ["min:", min, "max:", max, "avg:", mean, count, "samples)" | "sample)"] => (
                    min.strip_suffix(',')?,
                    max.strip_suffix(',')?,
                    *mean,
                    count.strip_prefix('(')?,
                ),
                _ => return None,
            };
            Some(LatencyProbe {
                min_ms: min.parse().ok()?,
                max_ms: max.parse().ok()?,
                mean_ms: mean.parse().ok()?,
                samples: count.parse().ok()?,
            })
        })
        .filter(LatencyProbe::is_credible)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The module
// ---------------------------------------------------------------------------

/// One measured command: what to ask `redis-benchmark` for, and what to call it.
struct Shape {
    /// The `-t` argument.
    command: &'static str,
    /// Metric key.
    key: &'static str,
    label: &'static str,
    /// Pipeline depth, when this shape batches.
    pipeline: Option<&'static str>,
}

const SHAPES: &[Shape] = &[
    Shape {
        command: "get",
        key: "get.throughput",
        label: "GET",
        pipeline: None,
    },
    Shape {
        command: "get",
        key: "pipelined.throughput",
        label: "GET, pipelined 16 deep",
        pipeline: Some(PIPELINE),
    },
    // Writes run last so that both GET phases see the same verified fixture.
    Shape {
        command: "set",
        key: "set.throughput",
        label: "SET",
        pipeline: None,
    },
    Shape {
        command: "incr",
        key: "incr.throughput",
        label: "INCR",
        pipeline: None,
    },
];

pub struct DatabaseCache {
    manifest: ModuleManifest,
}

impl Default for DatabaseCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseCache {
    pub fn new() -> Self {
        // Justified `expect`: `MODULE_ID` is a compile-time constant whose
        // conformance to the `ModuleId` grammar is asserted by a unit test in
        // this file, so this cannot fail in a built binary.
        #[allow(clippy::expect_used)]
        let id = ModuleId::new(MODULE_ID).expect("MODULE_ID is a valid module id");
        Self {
            manifest: ModuleManifest {
                id,
                version: VERSION.into(),
                title: "In-memory cache".into(),
                purpose: "Measure key-value throughput against a Valkey instance this agent \
                          creates in a container and destroys when the module ends - never \
                          against a cache already on this machine."
                    .into(),
                repetition_policy: RepetitionPolicy::Fixed,
                safety_class: SafetyClass::ProvisionsServices,
                dependencies: vec![
                    crate::container::LIMITS_REQUIREMENT.into(),
                    "Docker on /var/run/docker.sock or local Podman, with Valkey preloaded by digest".into(),
                    // The ceiling the isolation tier applies, not what a
                    // 10,000-key cache needs, which is a rounding error beside
                    // it. Preflight is where an operator agrees to the largest
                    // amount this could take, not the likeliest.
                    "1 GiB of free memory, which is the sandbox's ceiling rather than what this \
                     workload uses"
                        .into(),
                ],
                max_bytes_written: 0,
                max_network_bytes: 0,
                cleanup: "The module removes its container, including on failure. After a crash or daemon outage, check the per-run label com.getdarc.darcbench.run and confirm the run has stopped before removing leftovers.".into(),
                validation: vec![
                    "Each phase must add exactly 100,000 calls of the requested command and no rejected or failed commands. Duplicate rate rows invalidate the workload.".into(),
                    "Both GET phases must each add 100,000 keyspace hits and zero misses after verification of 10,000 preloaded 64-byte values. Missing counters or a missing GET rate invalidate the workload.".into(),
                    "Check each reported rate against the client's integer millisecond ticks and the enclosing monotonic duration. Withhold missing write rates.".into(),
                    "The idle PING probe must have an attainable rounded mean, consistent extrema and a compatible clock. Preserve zero values, flag limited resolution and exclude zero denominators from scoring.".into(),
                    "Run only the image pinned by digest.".into(),
                ],
                limitations: vec![
                    "The service counters include the Valkey client, setup and readiness. Memory peak covers the entire container lifetime.".into(),
                    "The load generator is closed-loop. The client slows when the server stalls. Latency percentiles under load are published nowhere.".into(),
                    "The idle PING client measures integer milliseconds with a ten millisecond sleep between replies. Decimal digits in its mean describe rounding across samples.".into(),
                    "The benchmark client and server share a container. Their combined contention can limit observed throughput.".into(),
                    "Valkey uses the image's persistence settings. The data directory is a tmpfs, so any RDB snapshots go to memory.".into(),
                    "The workload uses the configured thread count. The service may also run background operations including snapshots.".into(),
                    "Each throughput metric is a single observation. The agent cannot estimate run-to-run variation from a single invocation.".into(),
                    "Redis proper is not measured. These figures apply to the pinned Valkey image.".into(),
                ],
                comparability: vec![
                    "valkey_image".into(),
                    "valkey_version".into(),
                    "clients".into(),
                    "value_bytes".into(),
                    "keyspace".into(),
                    "preloaded_keys".into(),
                    "requests_per_command".into(),
                    "pipeline_depth".into(),
                    "appendonly".into(),
                    "save".into(),
                    "io_threads".into(),
                    "data_directory_is_tmpfs".into(),
                    "sandbox".into(),
                ],
                stability_cv_bound: 0.15,
            },
        }
    }

    /// The `redis-benchmark` argument vector for one shape.
    ///
    /// A pure function, for the same reason `container::run_args` is one: it
    /// decides what is measured and where it is measured against, and both are
    /// testable without a server.
    fn shape_args(&self, shape: &Shape) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "redis-benchmark".into(),
            // The container's own loopback. redis-benchmark and the server are
            // in the same network namespace.
            "-h".into(),
            "127.0.0.1".into(),
            "-c".into(),
            CLIENTS.into(),
            "-n".into(),
            REQUESTS.to_string(),
            "-d".into(),
            VALUE_BYTES.into(),
            // Spread over a key space, so this measures a data structure
            // rather than one hash bucket and a CPU cache line.
            "-r".into(),
            KEYSPACE.into(),
            "-t".into(),
            shape.command.into(),
            // Machine-readable. The human format redraws in place and would
            // have to be parsed out of carriage returns.
            "--csv".into(),
        ];
        if let Some(depth) = shape.pipeline {
            args.push("-P".into());
            args.push(depth.into());
        }
        args
    }

    /// The unloaded round-trip probe.
    fn latency_args(&self) -> Vec<String> {
        vec![
            "redis-cli".into(),
            "-h".into(),
            "127.0.0.1".into(),
            "--latency".into(),
            "-i".into(),
            LATENCY_SECONDS.into(),
        ]
    }
}

impl BenchmarkModule for DatabaseCache {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    /// redis-benchmark and the server both run in a container this process did
    /// not fork, so none of their CPU can be attributed to this run.
    fn workload_runs_outside_this_process(&self) -> bool {
        true
    }

    /// The sandbox's ceiling, for the same reason `database.oltp` declares it:
    /// a container's memory is memory on the host, and preflight is where the
    /// operator agrees to it.
    ///
    /// The same figure as `database.oltp` even though a 10,000-key cache is
    /// far smaller than a pgbench dataset. The budget is a property of the
    /// isolation tier, not of the workload, and quoting the tier's ceiling is
    /// the honest answer to "how much of my machine could this take".
    fn estimated_peak_memory_bytes(&self, _params: &ModuleParams) -> u64 {
        crate::container::sandbox_memory_budget_bytes()
    }

    fn estimated_duration_s(&self, _params: &ModuleParams) -> u64 {
        // Includes fixture validation and the three untimed counter snapshots.
        // Fixed rather than derived from `params`: a repetition count that
        // varied with the profile would make two runs of the same machine
        // incomparable.
        100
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
        // Resolved before a runtime is looked for, so an operator on a machine
        // that *has* Docker gets the actionable reason rather than a
        // misleading "no container runtime".
        image.reference().map_err(not_measured)?;

        let runtime =
            Runtime::for_run(reporter, params.scratch_dir.as_deref()).map_err(not_measured)?;
        runtime.ensure_image_present(image).map_err(not_measured)?;
        runtime.probe_limits(image)?;

        // No environment at all. Valkey's image needs no credential to start,
        // and the container is on loopback for the length of one module - so a
        // password here would protect nothing and would be one more value in
        // an argument vector.
        let sandbox = Sandbox::launch(&runtime, image, runtime.id(), &[]).map_err(not_measured)?;
        let mut trace = CacheTrace::default();
        let outcome = self.measure(&sandbox, &mut trace).and_then(|mut output| {
            sandbox.record_resources(IMAGE_KEY, &mut output)?;
            Ok(output)
        });
        drop(sandbox);
        let value = serde_json::json!(trace);
        match runtime.finish(outcome) {
            Ok(mut output) => {
                output.context.insert("cache_trace".into(), value);
                Ok(output)
            }
            Err(error) => Err(error.with_evidence("cache_trace", value)),
        }
    }
}

impl DatabaseCache {
    /// Execute each fixed phase between server-side counter snapshots.
    /// Keep the external monotonic clock separate from the client's rate.
    fn throughput(
        &self,
        trace: &mut CacheTrace,
        mut run: impl FnMut(&[&str]) -> Result<(String, u64), ModuleError>,
    ) -> Result<ModuleOutput, ModuleError> {
        let mut metrics = Vec::new();
        let mut warnings = Vec::new();
        let mut context = serde_json::Map::new();
        let mut reads = serde_json::Map::new();
        if run(PRELOAD_ARGS)?.0.trim() != KEYSPACE {
            return Err(ModuleError::Workload(format!(
                "Valkey did not verify the {KEYSPACE} expected keys of {VALUE_BYTES} bytes"
            )));
        }
        let mut before = counters(&run(STATS_ARGS)?.0)?;
        trace.initial = Some(before);

        for shape in SHAPES {
            let args = self.shape_args(shape);
            let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
            let (csv, elapsed_ns) = run(&borrowed)?;
            // Count matching rows before parsing rates. A malformed duplicate
            // is still evidence of an ambiguous reply.
            if csv
                .lines()
                .filter(|line| {
                    line.split(',').next().is_some_and(|field| {
                        field
                            .trim()
                            .trim_matches('"')
                            .eq_ignore_ascii_case(shape.command)
                    })
                })
                .nth(1)
                .is_some()
            {
                return Err(ModuleError::Workload(format!(
                    "Ambiguous Valkey rates for {}",
                    shape.key
                )));
            }
            let rate = parse_csv(&csv)
                .into_iter()
                .find(|r| r.name.eq_ignore_ascii_case(shape.command))
                .map(|r| r.ops_per_second);
            if shape.command == "get" && rate.is_none() {
                return Err(ModuleError::Workload(format!(
                    "Missing Valkey rate for {}",
                    shape.key
                )));
            }
            let after = counters(&run(STATS_ARGS)?.0)?;
            trace.phases.push(RateWindow {
                elapsed_ns,
                reported_ops_per_second: rate,
                after,
            });
            verify_delta(before, after, shape)?;
            if shape.command == "get" {
                reads.insert(
                    shape.key.into(),
                    serde_json::json!({
                        "hits": after.hits - before.hits,
                        "misses": after.misses - before.misses,
                        "ops_per_second": rate,
                    }),
                );
            }
            before = after;

            match rate {
                Some(value) => {
                    if !rate_fits_clock(value, elapsed_ns) {
                        return Err(ModuleError::Workload(format!(
                            "Valkey rate for {} contradicts the client timer or monotonic clock",
                            shape.key
                        )));
                    }
                    metrics.push(Metric {
                        key: shape.metric().key.into(),
                        label: format!("{}, throughput", shape.label),
                        unit: shape.metric().unit.into(),
                        value,
                        direction: shape.metric().direction,
                        summary: single(value),
                        samples: Vec::new(),
                        outliers: Vec::new(),
                        measures_dispersion: false,
                        tail_quantile: false,
                    });
                }
                None => warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "No usable rate for {}. The server confirmed the work.",
                        shape.label
                    ),
                    metric_key: Some(shape.key.to_string()),
                }),
            }
        }
        context.insert("preloaded_keys".into(), serde_json::json!(10_000));
        context.insert("read_phases".into(), reads.into());
        Ok(ModuleOutput {
            metrics,
            warnings,
            context,
        })
    }

    fn measure(
        &self,
        sandbox: &Sandbox<'_>,
        trace: &mut CacheTrace,
    ) -> Result<ModuleOutput, ModuleError> {
        let timed = |args: &[&str]| {
            let start = Instant::now();
            let output = sandbox.exec(args, EXEC_TIMEOUT).map_err(not_measured)?;
            let elapsed_ns = start.elapsed().as_nanos().try_into().unwrap_or(u64::MAX);
            Ok::<_, ModuleError>((output, elapsed_ns))
        };
        let mut output = self.throughput(trace, |args| {
            let (result, elapsed_ns) = timed(args)?;
            if !result.succeeded() {
                return Err(ModuleError::Workload(format!(
                    "{} exited unsuccessfully during the Valkey workload",
                    args[0]
                )));
            }
            Ok((result.stdout, elapsed_ns))
        })?;

        let args = self.latency_args();
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let (result, elapsed_ns) = timed(&borrowed)?;
        let probe = if result.succeeded() {
            parse_latency(&result.stdout)
        } else {
            LatencyProbe::default()
        };
        let window = ProbeWindow {
            elapsed_ns,
            reported: probe.is_credible().then_some(probe),
        };
        trace.probe = Some(window);
        if !window.fits_clock() {
            return Err(ModuleError::Workload(
                "The Valkey latency probe contradicts its monotonic clock.".into(),
            ));
        }
        add_probe(&mut output, window.reported);
        let context = &mut output.context;
        context.extend(self.disclosure(sandbox, &probe));
        // The digest, not just the version. Two runs of the same server version
        // from two different images are not the same measurement, and this key
        // was declared in `comparability` and recorded nowhere.
        context.insert(
            "valkey_image".to_string(),
            serde_json::Value::String(
                Image::from_allow_list(IMAGE_KEY)
                    .and_then(|image| image.reference().ok())
                    .unwrap_or("unknown")
                    .to_string(),
            ),
        );
        context.insert(
            "image_fetched_during_this_run".into(),
            serde_json::Value::Bool(false),
        );

        Ok(output)
    }

    /// Everything the bundle must disclose about what was measured.
    fn disclosure(
        &self,
        sandbox: &Sandbox<'_>,
        probe: &LatencyProbe,
    ) -> serde_json::Map<String, serde_json::Value> {
        let config = |name: &str| -> String {
            sandbox
                .exec(
                    &["redis-cli", "-h", "127.0.0.1", "config", "get", name],
                    Duration::from_secs(30),
                )
                .ok()
                .filter(|output| output.succeeded())
                // `CONFIG GET` answers with the name and then the value; the
                // value is the second line.
                .and_then(|output| {
                    output
                        .stdout
                        .lines()
                        .nth(1)
                        .map(|value| value.trim().to_string())
                })
                // An empty "save" is a real configuration with no snapshot schedule.
                .filter(|value| !value.is_empty() || name == "save")
                .unwrap_or_else(|| "unknown".to_string())
        };

        let version = sandbox
            .exec(
                &["redis-cli", "-h", "127.0.0.1", "info", "server"],
                Duration::from_secs(30),
            )
            .ok()
            .filter(|output| output.succeeded())
            .and_then(|output| {
                output
                    .stdout
                    .lines()
                    .find_map(|line| {
                        line.trim()
                            .strip_prefix("valkey_version:")
                            .map(str::to_string)
                    })
                    .or_else(|| {
                        output.stdout.lines().find_map(|line| {
                            line.trim()
                                .strip_prefix("redis_version:")
                                .map(str::to_string)
                        })
                    })
            })
            .unwrap_or_else(|| "unknown".to_string());

        let mut context = serde_json::Map::new();
        for (key, value) in [
            ("valkey_version".to_string(), version),
            ("clients".to_string(), CLIENTS.to_string()),
            ("requests_per_command".to_string(), REQUESTS.to_string()),
            ("value_bytes".to_string(), VALUE_BYTES.to_string()),
            ("keyspace".to_string(), KEYSPACE.to_string()),
            ("pipeline_depth".to_string(), PIPELINE.to_string()),
            // The two settings that decide whether the dataset survives a
            // restart. Recorded, never changed.
            ("appendonly".to_string(), config("appendonly")),
            ("save".to_string(), config("save")),
            ("maxmemory".to_string(), config("maxmemory")),
            ("maxmemory_policy".to_string(), config("maxmemory-policy")),
            // Valkey 8 can serve I/O on several threads, which changes what
            // these numbers mean by a large factor.
            ("io_threads".to_string(), config("io-threads")),
            (
                "roundtrip_probe_samples".to_string(),
                probe.samples.to_string(),
            ),
            (
                "data_directory_is_tmpfs".to_string(),
                "yes - any RDB snapshots go to memory".to_string(),
            ),
            (
                "latency_under_load".to_string(),
                "not measured. redis-benchmark is closed-loop and has no rate limiter, so its \
                 percentile columns describe an experiment in which offered load fell whenever \
                 the server slowed. Publishing one beside a coordinated-omission-corrected \
                 figure would invite exactly the comparison that makes it wrong."
                    .to_string(),
            ),
            (
                "client_shares_the_container".to_string(),
                "yes - redis-benchmark runs beside the server, so its CPU is CPU the server did \
                 not get. Every figure here is a floor."
                    .to_string(),
            ),
        ] {
            context.insert(key, serde_json::Value::String(value));
        }
        context
    }
}

fn add_probe(output: &mut ModuleOutput, reported: Option<LatencyProbe>) {
    let Some(probe) = reported else {
        output.warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message:
                "No feasible unloaded round-trip summary was reported. Both metrics are withheld."
                    .into(),
            metric_key: Some(ROUNDTRIP_MEAN.key.into()),
        });
        return;
    };
    for (spec, label, value) in [
        (
            ROUNDTRIP_MEAN,
            "Round-trip on an idle server, mean",
            probe.mean_ms,
        ),
        (
            ROUNDTRIP_MAX,
            "Round-trip on an idle server, worst observed",
            probe.max_ms as f64,
        ),
    ] {
        if value == 0.0 {
            output.warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                message: format!("{} was zero at the client's timing resolution. The observation is retained and cannot enter the score.",spec.key),
                metric_key: Some(spec.key.into()),
            });
        }
        output.metrics.push(Metric {
            key: spec.key.into(),
            label: label.into(),
            unit: spec.unit.into(),
            value,
            direction: spec.direction,
            summary: single(value),
            samples: Vec::new(),
            outliers: Vec::new(),
            measures_dispersion: false,
            tail_quantile: false,
        });
    }
}

/// A [`Summary`] for a figure that has exactly one observation.
///
/// `redis-benchmark` reports a rate rather than per-operation timings, so there
/// is no distribution to describe. `cv` is `None` rather than zero: zero claims
/// the measurement was perfectly stable, `None` says it was measured once.
fn single(value: f64) -> Summary {
    Summary {
        n: 1,
        min: value,
        max: value,
        mean: value,
        median: value,
        stddev: 0.0,
        cv: None,
        // One observation has no distribution, so it has no spread of any
        // kind - the same reason `cv` and `ci95` are `None` rather than zero.
        mad: None,
        ci95: None,
    }
}

/// Turns a container failure into a precondition failure.
///
/// Every one of them is "this module was not measured", never "measure
/// something else instead". A Redis on a production host is usually the session
/// store, and this workload writes keys - so there is no value of any container
/// error for which pointing at a cache on this machine would be acceptable.
fn not_measured(error: ContainerError) -> ModuleError {
    error.into()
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
        let module = DatabaseCache::new();
        assert_eq!(
            module.manifest().safety_class,
            SafetyClass::ProvisionsServices
        );
        assert_eq!(module.manifest().max_bytes_written, 0);
        assert_eq!(module.manifest().max_network_bytes, 0);
    }

    #[test]
    fn published_validation_and_comparability_match_the_cache_workload() {
        let module = DatabaseCache::new();
        let published: serde_json::Value = serde_json::from_str(include_str!(
            "../../../benchmarks/database/database.cache.json"
        ))
        .unwrap();
        let manifest = serde_json::to_value(module.manifest()).unwrap();
        for field in ["validation", "comparability"] {
            assert_eq!(published[field], manifest[field], "{field}");
        }
    }

    #[test]
    fn no_phase_can_reach_a_cache_outside_its_container() {
        // T-DB at the level of the argument vector. A Redis on a production
        // host is usually the session store and this workload writes keys, so
        // a run pointed at one would evict live sessions to make room.
        let module = DatabaseCache::new();
        let mut vectors: Vec<Vec<String>> = SHAPES.iter().map(|s| module.shape_args(s)).collect();
        vectors.push(module.latency_args());
        for args in [PRELOAD_ARGS, STATS_ARGS] {
            vectors.push(args.iter().map(|s| s.to_string()).collect());
        }
        for args in vectors {
            let host = args.iter().position(|a| a == "-h").expect("no host");
            assert_eq!(args[host + 1], "127.0.0.1");
            for forbidden in ["-p", "--user", "-a", "--pass", "-u", "--cluster"] {
                assert!(
                    !args.iter().any(|a| a == forbidden),
                    "`{forbidden}` reached the argument vector: {args:?}"
                );
            }
        }
    }

    // An offline transcript. The nonzero baselines include preparation and
    // make it impossible to pass by treating the cumulative counters as deltas.
    // Counter snapshots after preload and each of the four serial phases.
    const RESPONSES: [&str; 10] = [
        "10000\n",
        "# Stats\r\nkeyspace_hits:10000\r\nkeyspace_misses:2\r\n\
         cmdstat_get:calls=10000,usec=55,usec_per_call=0.01,rejected_calls=0,failed_calls=0\r\n\
         cmdstat_set:calls=10000,rejected_calls=0,failed_calls=0\r\n",
        "\"GET\",\"100000.00\"\n",
        "keyspace_hits:110000\nkeyspace_misses:2\n\
         cmdstat_get:calls=110000,rejected_calls=0,failed_calls=0\n\
         cmdstat_set:calls=10000,rejected_calls=0,failed_calls=0\n",
        "\"GET\",\"400000.00\"\n",
        "keyspace_hits:210000\nkeyspace_misses:2\n\
         cmdstat_get:calls=210000,rejected_calls=0,failed_calls=0\n\
         cmdstat_set:calls=10000,rejected_calls=0,failed_calls=0\n",
        "\"SET\",\"80000.00\"\n",
        "keyspace_hits:210000\nkeyspace_misses:2\n\
         cmdstat_get:calls=210000,rejected_calls=0,failed_calls=0\n\
         cmdstat_set:calls=110000,rejected_calls=0,failed_calls=0\n",
        "\"INCR\",\"62500.00\"\n",
        "keyspace_hits:210000\nkeyspace_misses:2\n\
         cmdstat_get:calls=210000,rejected_calls=0,failed_calls=0\n\
         cmdstat_set:calls=110000,rejected_calls=0,failed_calls=0\n\
         cmdstat_incr:calls=100000,rejected_calls=0,failed_calls=0\n",
    ];

    fn transcript_rates(
        mut run: impl FnMut(&[&str]) -> Result<String, ModuleError>,
    ) -> Result<ModuleOutput, ModuleError> {
        let mut trace = CacheTrace::default();
        DatabaseCache::new().throughput(&mut trace, |args| Ok((run(args)?, 2_000_000_000)))
    }
    #[test]
    fn both_gets_read_the_verified_fixture_before_any_measured_write() {
        let get: Vec<_> =
            "redis-benchmark -h 127.0.0.1 -c 50 -n 100000 -d 64 -r 10000 -t get --csv"
                .split_ascii_whitespace()
                .collect();
        let mut pipelined = get.clone();
        pipelined.extend(["-P", "16"]);
        let expected = [
            PRELOAD_ARGS,
            STATS_ARGS,
            &get,
            STATS_ARGS,
            &pipelined,
            STATS_ARGS,
        ];
        assert_eq!(PRELOAD_ARGS[4..], ["EVAL", PRELOAD, "0", "10000", "64"]);
        assert!(PRELOAD.contains("string.format('key:%012d', i)"));
        assert!(PRELOAD.contains("redis.call('GET'"));
        let mut step = 0;
        let output = transcript_rates(|args| {
            if let Some(expected) = expected.get(step) {
                assert_eq!(args, *expected);
            } else if matches!(step, 7 | 9) {
                assert_eq!(args, STATS_ARGS);
            } else {
                assert_eq!(args[12], if step == 6 { "set" } else { "incr" });
            }
            let reply = RESPONSES[step].to_string();
            step += 1;
            Ok(reply)
        })
        .unwrap();
        assert_eq!(step, RESPONSES.len());
        assert!(output.warnings.is_empty());
        assert_eq!(output.metrics.len(), 4);
        assert_eq!(output.context["preloaded_keys"], 10_000);
        let reads = &output.context["read_phases"];
        assert_eq!(reads.as_object().unwrap().len(), 2);
        for (key, rate) in [
            ("get.throughput", 100000.0),
            ("pipelined.throughput", 400000.0),
        ] {
            assert_eq!(output.metric_value(key), Some(rate));
            assert_eq!(
                reads[key],
                serde_json::json!({
                    "hits": 100_000, "misses": 0, "ops_per_second": rate
                })
            );
        }
    }

    #[test]
    fn an_empty_cache_or_inconsistent_read_evidence_stops_the_workload() {
        for (index, replacement) in [
            (0, "-1"),
            (0, "9999"),
            (0, "10001"),
            (0, "ERR script failed"),
            (1, "keyspace_hits:0"),
            (1, "keyspace_hits:0\nkeyspace_misses:2\nkeyspace_hits:10000"),
            (2, "\"SET\",\"121313.7\""),
            (2, "\"GET\",\"100000.0\"\n\"GET\",\"250000.0\""),
            (3, "keyspace_hits:10000\nkeyspace_misses:100002"),
            (3, "keyspace_hits:109999\nkeyspace_misses:3"),
            (3, "keyspace_hits:110001\nkeyspace_misses:2"),
            (4, "\"GET\",\"0\""),
            (5, "keyspace_hits:210000\nkeyspace_misses:3"),
            (5, "keyspace_hits:100000\nkeyspace_misses:2"),
            (5, "keyspace_hits:210000\nkeyspace_misses:1"),
            (5, "keyspace_hits:210000\nkeyspace_misses:2.5"),
        ] {
            let mut transcript = RESPONSES;
            transcript[index] = replacement;
            let mut replies = transcript.into_iter();
            let result = transcript_rates(|_| Ok(replies.next().unwrap().into()));
            assert!(
                matches!(result, Err(ModuleError::Workload(_))),
                "step {index}: {replacement:?}"
            );
            assert_eq!(replies.len(), RESPONSES.len() - index - 1);
        }
    }

    #[test]
    fn check_server_calls_on_both_write_phases_and_reject_malformed_counters() {
        for (step, field, replacement) in [
            (7, "calls=110000,", "calls=109999,"),
            (7, "calls=110000,", "calls=110001,"),
            (9, "calls=100000,", "calls=0,"),
            (9, "calls=100000,", "calls=100000,calls=100000,"),
            (9, "rejected_calls=0", "rejected_calls=1"),
            (9, "failed_calls=0", "failed_calls=1"),
            (9, "failed_calls=0", "failed_calls=abc"),
            (9, "failed_calls=0", "failed_calls=18446744073709551615"),
            (9, "cmdstat_incr", "cmdstat_set"),
        ] {
            let invalid = RESPONSES[step].replace(field, replacement);
            let mut transcript = RESPONSES;
            transcript[step] = &invalid;
            let mut replies = transcript.iter();
            let outcome = transcript_rates(|_| Ok(replies.next().unwrap().to_string()));
            assert!(outcome.is_err(), "{step} {replacement}");
            assert_eq!(replies.len(), RESPONSES.len() - step - 1);
        }
    }

    #[test]
    fn preserve_zero_readings_and_flag_each_unscored_value() {
        for (line, flags) in [
            ("0 0 0.00 471", 2),
            ("0 1 0.00 471", 1),
            ("0 1 0.01 471", 0),
        ] {
            let mut output = ModuleOutput {
                metrics: vec![],
                warnings: vec![],
                context: serde_json::Map::new(),
            };
            let probe = parse_latency(line);
            add_probe(&mut output, Some(probe));
            assert_eq!(output.metric_value(ROUNDTRIP_MEAN.key), Some(probe.mean_ms));
            assert_eq!(
                output.metric_value(ROUNDTRIP_MAX.key),
                Some(probe.max_ms as f64)
            );
            assert_eq!(output.warnings.len(), flags);
            assert!(output.warnings.iter().all(|w| w.code.degrades_result()));
        }
    }

    #[test]
    fn duplicate_write_rates_cannot_select_the_more_favourable_observation() {
        for (i, command) in [(6, "SET"), (8, "INCR")] {
            for other in ["1.00", "800000.00", "NaN"] {
                let extra = format!("{}\"{command}\",\"{other}\"\n", RESPONSES[i]);
                let mut transcript = RESPONSES;
                transcript[i] = &extra;
                let mut replies = transcript.iter();
                let result = transcript_rates(|_| Ok(replies.next().unwrap().to_string()));
                assert!(
                    matches!(result, Err(ModuleError::Workload(_))),
                    "{command} {other}"
                );
            }
        }
    }

    #[test]
    fn rounded_latency_requires_a_possible_integer_total_and_both_extrema() {
        for line in [
            "0 1 0.50 1",
            "0 4 0.01 10",
            "0 1 0.25 3",
            "1 3 2.99 10",
            "0.5 1 0.50 10",
            "1 1 1.001 1",
            "0 1 0.00 200",
            "0 1 0.123 1000",
        ] {
            assert!(!parse_latency(line).is_credible(), "{line}");
        }
        for line in [
            "0 0 0.00 471",
            "0 1 0.00 471",
            "1 3 2.80 10",
            "0 1 0.33 3",
            "1 1 1.00 1",
            "0 1 0.01 200",
            "0 2 0.23 471",
        ] {
            assert!(parse_latency(line).is_credible(), "{line}");
        }
    }

    #[test]
    fn cancellation_stops_before_the_next_cache_command() {
        for stop in 0..RESPONSES.len() {
            let mut replies = RESPONSES.iter().take(stop);
            let result = transcript_rates(|_| {
                replies
                    .next()
                    .map(|s| s.to_string())
                    .ok_or(ModuleError::Cancelled)
            });
            assert!(matches!(result, Err(ModuleError::Cancelled)));
        }
    }
    #[test]
    fn no_closed_loop_percentile_is_ever_asked_for_or_reported() {
        // The decision this module rests on. redis-benchmark prints p50/p95/p99
        // columns that are easy to parse and would look authoritative; they are
        // percentiles of an experiment in which offered load fell whenever the
        // server slowed.
        let module = DatabaseCache::new();
        let manifest = module.manifest();

        // Nothing in the metric vocabulary offers a loaded percentile.
        for shape in SHAPES {
            assert!(!shape.key.contains("p50"), "{}", shape.key);
            assert!(!shape.key.contains("p95"), "{}", shape.key);
            assert!(!shape.key.contains("p99"), "{}", shape.key);
            assert!(!shape.key.contains("latency"), "{}", shape.key);
        }
        // The only latency keys say `unloaded` in their own names.
        for key in ["roundtrip.unloaded_mean", "roundtrip.unloaded_max"] {
            assert!(key.contains("unloaded"));
        }
        // And the gap is declared rather than left to be noticed.
        assert!(
            manifest
                .limitations
                .iter()
                .any(|note| note.contains("closed-loop") && note.contains("published nowhere")),
            "the missing latency-under-load metric must be a declared limitation"
        );
    }

    #[test]
    fn the_parser_reads_only_the_two_columns_that_never_moved() {
        // Modern builds emit a header and eight columns; older ones emit two
        // and no header. Both must parse, and the latency columns must be
        // ignored rather than read into something.
        let modern = "\"test\",\"rps\",\"avg_latency_ms\",\"min_latency_ms\",\"p50_latency_ms\",\
                      \"p95_latency_ms\",\"p99_latency_ms\",\"max_latency_ms\"\n\
                      \"GET\",\"148588.41\",\"0.167\",\"0.032\",\"0.159\",\"0.255\",\"0.399\",\"1.911\"\n";
        let results = parse_csv(modern);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "GET");
        assert_eq!(results[0].ops_per_second, 148588.41);

        let old = "\"SET\",\"120481.93\"\n\"GET\",\"131233.60\"\n";
        let results = parse_csv(old);
        assert_eq!(results.len(), 2);
        assert_eq!(results[1].ops_per_second, 131233.60);
    }

    #[test]
    fn a_header_row_is_never_read_as_a_result() {
        // Recognised by its literal first field rather than by position, so a
        // future version that prints a banner first does not turn the header
        // into a measurement.
        let results = parse_csv("some banner line\n\"test\",\"rps\"\n\"GET\",\"100.0\"\n");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "GET");
    }

    #[test]
    fn a_command_that_reported_nothing_produces_no_result_rather_than_a_zero() {
        // A zero ops/s reads as a server that could not perform the command at
        // all, rather than as a phase that did not run.
        assert!(parse_csv("Error: Connection refused\n").is_empty());
        assert!(parse_csv("\"GET\",\"0\"\n").is_empty());
        assert!(parse_csv("").is_empty());
    }

    #[test]
    fn the_latency_probe_reads_the_last_complete_line() {
        // The tool redraws one line in place, so the output holds every
        // intermediate state and only the last one is the result.
        let output = "min: 0, max: 1, avg: 0.05 (100 samples)\n\
                      min: 0, max: 3, avg: 0.09 (4213 samples)\n";
        let probe = parse_latency(output);
        assert_eq!(probe.min_ms, 0);
        assert_eq!(probe.max_ms, 3);
        assert_eq!(probe.mean_ms, 0.09);
        assert_eq!(probe.samples, 4213);
        assert!(probe.is_credible());
    }

    #[test]
    fn the_latency_probe_reads_the_format_a_pipe_actually_gets() {
        // Verbatim from `docker exec valkey redis-cli --latency -i 5` with
        // stdout captured, which is the only way this module ever invokes it.
        // No labels, no redraw, one line: min, max, avg, samples.
        //
        // The parser was written from the documented format and returned zero
        // samples from this on every run on every machine. It was found by
        // running the module against a real daemon and not before, because a
        // fixture written from the documentation agrees with a parser written
        // from the documentation. This test is that fixture replaced with an
        // observation.
        let probe = parse_latency("0 2 0.23 471\n");
        assert_eq!(probe.min_ms, 0);
        assert_eq!(probe.max_ms, 2);
        assert_eq!(probe.mean_ms, 0.23);
        assert_eq!(probe.samples, 471);
        assert!(probe.is_credible());
    }

    #[test]
    fn a_bare_line_that_is_not_the_result_is_not_read_as_one() {
        // The piped format has no labels to key off, so the only thing
        // separating it from any other line is its shape. Four numbers and
        // nothing else - a looser match would put a version banner or a
        // partial line into a benchmark result.
        assert!(!parse_latency("0 2 0.23\n").is_credible());
        assert!(!parse_latency("0 2 0.23 471 88\n").is_credible());
        assert!(!parse_latency("Warning: 0 2 0.23 471\n").is_credible());
        // And a well-shaped line still has to describe a probe that ran.
        assert!(!parse_latency("0 0 0.00 0\n").is_credible());
        assert!(!parse_latency("0 2 0.23 -5\n").is_credible());
    }

    #[test]
    fn latency_requires_complete_fields_and_a_whole_sample_count() {
        for count in ["4.5", "inf", "18446744073709551616"] {
            assert!(!parse_latency(&format!("0 2 0.23 {count}")).is_credible());
            let labelled = format!("min: 0, max: 2, avg: 0.23 ({count} samples)");
            assert!(!parse_latency(&labelled).is_credible());
        }
        assert!(!parse_latency("avg: 0.00 (1 sample)").is_credible());
        assert!(!parse_latency("min: 0, max: 1, avg: ? (12 samples)").is_credible());
        assert_eq!(parse_latency("0 1 2.00 12").samples, 0);
        let redraw = "min: 0, max: 0, avg: 0.00 (1 sample)\rmin: 0, max: 1, avg: 0.50 (2 samples)";
        assert_eq!(parse_latency(redraw).samples, 2);
    }

    #[test]
    fn a_latency_probe_that_collected_nothing_is_not_credible() {
        // A mean of zero from a parse that found nothing would read as an
        // extraordinarily fast machine.
        assert!(!parse_latency("Could not connect\n").is_credible());
        assert!(!parse_latency("").is_credible());
        assert!(!parse_latency("min: 0, max: 0, avg: 0.00 (0 samples)\n").is_credible());
    }

    #[test]
    fn the_workload_spreads_over_a_key_space_and_stays_small() {
        // Without `-r` redis-benchmark hammers a single key, which measures one
        // hash bucket and a CPU cache line rather than a data structure. And a
        // large value would turn this into a memory bandwidth measurement,
        // which memory.bandwidth already makes directly and scores under
        // Memory.
        let module = DatabaseCache::new();
        let args = module.shape_args(&SHAPES[0]);
        let keyspace = args.iter().position(|a| a == "-r").expect("no key space");
        assert_eq!(args[keyspace + 1], KEYSPACE);
        assert!(VALUE_BYTES.parse::<usize>().unwrap() <= 1024);
    }

    #[test]
    fn exactly_one_shape_is_pipelined_and_it_says_so_in_its_key() {
        // The value of the pipelined phase is the difference from the others -
        // how much of a cache's cost is syscalls and round-trips rather than
        // the data structure. A reader has to be able to tell which is which.
        let module = DatabaseCache::new();
        let pipelined: Vec<&Shape> = SHAPES.iter().filter(|s| s.pipeline.is_some()).collect();
        assert_eq!(pipelined.len(), 1);
        assert!(pipelined[0].key.contains("pipelined"));

        let args = module.shape_args(pipelined[0]);
        let depth = args.iter().position(|a| a == "-P").expect("no pipeline");
        assert_eq!(args[depth + 1], PIPELINE);

        for shape in SHAPES.iter().filter(|s| s.pipeline.is_none()) {
            assert!(
                !module.shape_args(shape).iter().any(|a| a == "-P"),
                "{} must not be pipelined",
                shape.key
            );
        }
    }

    #[test]
    fn persistence_settings_are_disclosed_and_never_set() {
        // Turning off appendonly and save raises write throughput and publishes
        // a number no production system can reproduce.
        let manifest = DatabaseCache::new().manifest().clone();
        for key in ["appendonly", "save", "io_threads"] {
            assert!(
                manifest.comparability.contains(&key.to_string()),
                "{key} is not declared as a comparability key"
            );
        }
        let module = DatabaseCache::new();
        for shape in SHAPES {
            let args = module.shape_args(shape).join(" ");
            assert!(!args.contains("appendonly"));
            assert!(!args.contains("config"));
        }
    }

    #[test]
    fn the_manifest_says_redis_itself_is_not_measured() {
        // Valkey is the fork the distributions moved to. Measuring only one of
        // two near-identical servers is a choice, and a choice a reader should
        // find stated rather than infer from an absence.
        let manifest = DatabaseCache::new().manifest().clone();
        assert!(manifest
            .limitations
            .iter()
            .any(|note| note.contains("Redis proper is not measured")));
    }
}
