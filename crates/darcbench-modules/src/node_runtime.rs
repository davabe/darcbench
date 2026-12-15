//! `node.runtime` - the Phase 3 Node.js module.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `json.stringify` | ops/s | Serialising a response body: where every API request ends |
//! | `json.parse` | ops/s | Reading a request body or a cached blob |
//! | `ssr.render` | ops/s | Server-side rendering, reduced to what every framework compiles to |
//! | `crypto.hash` | ops/s | Sessions, ETags, cache keys, integrity checks |
//! | `async.fileio` | ops/s | The event loop and the libuv thread pool between the CPU work |
//! | `module.load` | ops/s | A 64-module dependency tree resolved and compiled: cold-start cost |
//! | `startup.cold` | ms | Process creation and V8 start-up, per invocation without a warm worker |
//!
//! # Dependency installation is not build performance
//!
//! `docs/BENCHMARK-METHODOLOGY.md` is explicit: *"Node.js runs must separate
//! dependency installation from compilation - package download time is network
//! measurement, not build performance."*
//!
//! This module satisfies that in the strongest available way: it never installs
//! anything. `module.load` generates its own 64-module tree and measures
//! resolution, compilation and first execution with the require cache cleared
//! between iterations, which is the compile half of a cold start with the
//! download half structurally absent rather than merely subtracted. An
//! `npm install` benchmark would measure a registry, a CDN and a lockfile
//! resolver, which is `network.transfer`'s question and not this one.
//!
//! # It measures the operator's Node, and that is the point
//!
//! Same reasoning as `php.runtime`, and the same cost: comparability is
//! conditional, so every run discloses the Node version, the V8 version, the
//! architecture, whether the build is jitless, and the heap limit. Two Node
//! results from different major versions are not comparable, because V8 changes
//! what the same JavaScript costs between them.
//!
//! Executing a discovered binary is guarded by [`crate::runtime_exec`] - a
//! compile-time path allow-list, a safe-path check on the binary and every
//! ancestor directory, fixed argv, no shell, a cleared environment and a hard
//! timeout. See
//! [ADR-0013](../../../docs/adr/0013-executing-a-discovered-runtime.md) and
//! `docs/THREAT-MODEL.md` T-EXEC.
//!
//! **`nvm`, `fnm` and `volta` installs are not measured**, and that is not an
//! oversight. They live under `$HOME`, which is not a fixed path and is owned
//! by an ordinary user - so they fail the safe-path check by construction. A
//! benchmark running as root must not execute a binary the user it is
//! benchmarking for can rewrite. The refusal is reported, so an operator whose
//! Node is installed that way learns why rather than seeing an empty result.
//!
//! # What it deliberately does not measure
//!
//! - **`npm install`.** See above.
//! - **Worker threads and clustering.** Node's concurrency story for a web
//!   server is one process per core behind a load balancer, which is a
//!   deployment property rather than a machine one, and `web.static` already
//!   measures what the machine does with many concurrent connections.
//! - **TypeScript compilation.** It needs a toolchain this module would have to
//!   install, which is the thing the methodology says not to fold in.

use std::time::Duration;

use crate::registry::MetricSpec;
use darcbench_protocol::metrics::{Warning, WarningCode};
use darcbench_protocol::ModuleId;

use crate::harness::{try_calibrate_with, try_calibrate_with_limit};
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPolicy, SafetyClass,
};
use crate::runtime_exec::{self, Interpreter, ScriptFile};

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "2.0.0";
const FILE_BYTES: u64 = 4096;
const FILE_OPS: u64 = 8192;
const MODULE_TREE_LIMIT: u64 = 64 * 1024;

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "node.runtime";

const STARTUP: MetricSpec = MetricSpec::lower("startup.cold", "ms");

impl Workload {
    const fn metric(&self) -> MetricSpec {
        MetricSpec::higher(self.key, "ops/s")
    }
}

#[cfg(test)]
pub(crate) fn metric_specs() -> Vec<MetricSpec> {
    WORKLOADS
        .iter()
        .map(Workload::metric)
        .chain([STARTUP])
        .collect()
}

/// The workload script, compiled into the binary.
const BENCH_JS: &str = include_str!("../js/bench.cjs");

/// Name the script is written under, inside the agent's own scratch directory.
///
/// `.cjs` rather than `.js` so it stays CommonJS whatever a `package.json`
/// somewhere above the scratch directory says. `module.load` measures
/// `require`, and an accidental ESM reinterpretation would measure a different
/// loader.
const SCRIPT_NAME: &str = "darcbench-node-bench.cjs";

/// Where a Node binary may be executed from.
///
/// A compile-time allow-list, for the same reason `network.transfer`'s endpoint
/// table is one: `$PATH` is environment, and a benchmark that executes whatever
/// `node` resolves to executes whatever the environment says.
///
/// `/usr/local/bin` precedes `/usr/bin` because that is the order a default
/// `$PATH` uses, and a hand-installed Node there is what `node` actually
/// resolves to for the operator's own cron and shell.
///
/// Version-manager installs (`nvm`, `fnm`, `volta`, `asdf`) are absent because
/// they live under `$HOME` - not a fixed path, and owned by an ordinary user,
/// so they would fail the safe-path check anyway. Listing them would only turn
/// a clean "no Node found" into a confusing rejection.
const NODE_CANDIDATES: &[&str] = &[
    "/usr/local/bin/node",
    "/usr/bin/node",
    // Debian shipped the binary as `nodejs` for years and plenty of hosts still
    // have only that name.
    "/usr/bin/nodejs",
    "/usr/local/bin/nodejs",
    // The shape a tarball install from nodejs.org takes when an administrator
    // unpacks it into /opt.
    "/opt/node22/bin/node",
    "/opt/node20/bin/node",
    "/opt/node18/bin/node",
    "/opt/nodejs/bin/node",
];

/// Longest a single workload invocation may take before it is killed.
const INVOCATION_TIMEOUT: Duration = Duration::from_secs(120);

/// One measured workload.
struct Workload {
    /// Argument passed to the script.
    arg: &'static str,
    key: &'static str,
    label: &'static str,
}

const WORKLOADS: &[Workload] = &[
    Workload {
        arg: "json_stringify",
        key: "json.stringify",
        label: "JSON stringify",
    },
    Workload {
        arg: "json_parse",
        key: "json.parse",
        label: "JSON parse",
    },
    Workload {
        arg: "ssr_render",
        key: "ssr.render",
        label: "Server-side render",
    },
    Workload {
        arg: "crypto_hash",
        key: "crypto.hash",
        label: "SHA-256 hashing",
    },
    Workload {
        arg: "async_fileio",
        key: "async.fileio",
        label: "Async file I/O through the event loop",
    },
    Workload {
        arg: "module_load",
        key: "module.load",
        label: "Require a 64-module tree",
    },
];

/// One `{"kind":"measure",...}` line from the script.
#[derive(Debug, serde::Deserialize)]
struct Measurement {
    elapsed_ms: f64,
    checksum: u64,
    #[serde(default)]
    heap_used_bytes: u64,
}

pub struct NodeRuntime {
    manifest: ModuleManifest,
}

impl Default for NodeRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeRuntime {
    pub fn new() -> Self {
        // Justified `expect`: `MODULE_ID` is a compile-time constant whose
        // validity under the ModuleId grammar is asserted by a unit test in
        // this file. There is no runtime input here to fail on.
        #[allow(clippy::expect_used)]
        let id = ModuleId::new(MODULE_ID).expect("MODULE_ID is a valid module id");
        Self {
            manifest: ModuleManifest {
                id,
                version: VERSION.into(),
                title: "Node.js runtime".into(),
                purpose: "Measure how fast this machine runs Node.js: JSON, server-side \
                          rendering, hashing, event-loop file I/O, module loading and process \
                          start-up, against the runtime the operator installed, with its Node \
                          and V8 versions disclosed."
                    .into(),
                repetition_policy: RepetitionPolicy::Profiled,
                safety_class: SafetyClass::ProvisionsServices,
                dependencies: vec!["a Node.js binary at an allow-listed, root-owned path".into()],
                // The script, plus a 64-module tree and the small files the
                // async workload cycles through.
                max_bytes_written: 1024 * 1024,
                max_network_bytes: 0,
                cleanup: "Each invocation of the module owns a private scratch directory. The agent \
                          stops the runtime process group and removes the directory on return, error \
                          or cancellation. A process abort or power loss can leave a private directory \
                          that subsequent runs never reuse."
                    .into(),
                validation: vec![
                    "The runtime must be at an allow-listed path that is root-owned and writable \
                     only by root, along with every directory above it. A Node that fails that \
                     check is refused and the reason is reported."
                        .into(),
                    "Every workload returns a checksum, and a repetition whose checksum differs \
                     from the first is rejected: V8 is an optimising compiler, and a loop whose \
                     result is never observed is a loop it is entitled to delete."
                        .into(),
                    "Every metric needs at least three successful repetitions; below that it is \
                     withheld rather than reported from noise."
                        .into(),
                    "A jitless or lite-mode build of Node is disclosed and degrades the result: \
                     it runs an order of magnitude slower and would otherwise read as a slow \
                     machine."
                        .into(),
                ],
                limitations: vec![
                    "This measures the Node the operator installed, so results are comparable \
                     only between machines running the same major version - V8 changes what the \
                     same JavaScript costs between releases. The version is recorded in every \
                     bundle for exactly that reason."
                        .into(),
                    "Dependency installation is not measured at all, rather than measured and \
                     subtracted. `module.load` generates its own tree, so the download half of a \
                     cold start is structurally absent - which is what the methodology asks for, \
                     since package download time is a network measurement."
                        .into(),
                    "Version-manager installs (nvm, fnm, volta, asdf) are not measured. They live \
                     under $HOME, owned by an ordinary user, so a benchmark running as root must \
                     not execute them. The refusal is reported rather than silent."
                        .into(),
                    "`async.fileio` deliberately uses small files and shallow batches, so it \
                     measures the event loop and the libuv thread pool rather than the device. \
                     `storage.mixed` measures the device; doing it again here would put the same \
                     disk in two categories."
                        .into(),
                    "Worker threads and clustering are not measured. Node's concurrency story for \
                     a web server is one process per core behind a load balancer, which is a \
                     deployment property rather than a machine one."
                        .into(),
                    "`startup.cold` includes process creation as well as V8 start-up, because \
                     that is what an invocation without a warm worker actually pays."
                        .into(),
                ],
                comparability: vec![
                    "module.version".into(),
                    "agent.build_target".into(),
                    "node.version".into(),
                    "node.v8".into(),
                    "node.jitless".into(),
                ],
                // The methodology's `web.*` row: warn above 0.20.
                stability_cv_bound: 0.20,
            },
        }
    }

    /// Measures against an interpreter that has already been checked.
    fn measure(
        &self,
        interpreter: &Interpreter,
        rejections: &[runtime_exec::Rejection],
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        let scratch = params.scratch_dir.as_ref().ok_or_else(|| {
            ModuleError::Precondition(
                "no scratch directory was provided, and this module will not choose one of its \
                 own"
                .into(),
            )
        })?;
        let script = ScriptFile::write(scratch, SCRIPT_NAME, BENCH_JS)?;
        let invocation =
            runtime_exec::Invocation::new(interpreter, &script, INVOCATION_TIMEOUT, reporter);
        let description = invocation.describe(
            &["version", "v8", "uv", "arch"],
            &["jitless", "pointer_compression"],
        )?;
        let mut warnings = Vec::new();
        for rejection in rejections {
            warnings.push(Warning {
                code: WarningCode::Informational,
                message: format!(
                    "A Node binary at `{}` was not used because it {}. This is worth looking at \
                     independently of the benchmark: a binary a non-root user can replace is a \
                     privilege-escalation path on any machine that runs it as root.",
                    rejection.path.display(),
                    rejection.reason
                ),
                metric_key: None,
            });
        }
        if description
            .get("jitless")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let warning = Warning {
                code: WarningCode::ValidationFailed,
                message: "This Node was built without the JIT (lite mode). It runs an order of \
                          magnitude slower than the build anyone serves traffic with, so these \
                          numbers describe this binary rather than this machine."
                    .into(),
                metric_key: None,
            };
            reporter.warn(warning.clone());
            warnings.push(warning);
        }

        let total_units = WORKLOADS.len() as f64 + 1.0;
        let mut completed_units = 0.0;
        let mut metrics = Vec::new();
        let mut peak_heap = 0u64;
        let mut file_budget = None;
        let mut load_check = None;

        for workload in WORKLOADS {
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }

            let measure_once = |iterations: u64| -> Result<Measurement, ModuleError> {
                let measurement: Measurement = invocation.measure(workload.arg, iterations)?;
                if workload.arg == "async_fileio" && measurement.checksum != iterations * FILE_BYTES
                {
                    return Err(ModuleError::Workload("incomplete file readback".into()));
                }
                if workload.arg == "module_load" && measurement.checksum != iterations * 64 * 48 {
                    return Err(ModuleError::Workload("incomplete Node module tree".into()));
                }
                Ok(measurement)
            };
            // Calibrated on the script's *internal* elapsed time, so process
            // start-up does not enter the search. A machine with a slow fork
            // would otherwise be calibrated to do less work per repetition and
            // then reported as slow at JavaScript, which is a different claim.
            let iterations = if workload.arg == "async_fileio" {
                let mut probes = Vec::new();
                let mut probe_ops = 0;
                let selected =
                    try_calibrate_with_limit(params.target_rep_ms, reporter, FILE_OPS, |n| {
                        let result = measure_once(n)?;
                        probe_ops += n;
                        probes.push(
                            serde_json::json!({"iterations": n, "elapsed_ms": result.elapsed_ms}),
                        );
                        Ok(result.elapsed_ms)
                    })?;
                let reps = u64::from(params.warmup_reps) + u64::from(params.measured_reps);
                file_budget = Some(serde_json::json!({
                    "payload_bytes": FILE_BYTES,
                    "max_ops_per_invocation": FILE_OPS,
                    "iterations_per_rep": selected,
                    "calibration": probes,
                    "planned_payload_bytes": (probe_ops + reps * selected) * FILE_BYTES,
                }));
                selected
            } else {
                try_calibrate_with(params.target_rep_ms, reporter, |n| {
                    measure_once(n).map(|result| result.elapsed_ms)
                })?
            };
            let mut expected_checksum = None;
            let mut mismatched = false;
            let spec = workload.metric();
            let outcome = invocation.repetitions(
                params,
                spec.key,
                spec.unit,
                completed_units,
                total_units,
                |_rep| match measure_once(iterations) {
                    Ok(result) => {
                        match expected_checksum {
                            None => expected_checksum = Some(result.checksum),
                            // Exact equality is right here: the checksums are
                            // integer-valued sums that JSON happens to carry as
                            // numbers, so any difference at all means different
                            // work was done.
                            Some(expected) if expected != result.checksum => mismatched = true,
                            Some(_) => {}
                        }
                        peak_heap = peak_heap.max(result.heap_used_bytes);
                        let seconds = (result.elapsed_ms / 1000.0).max(f64::MIN_POSITIVE);
                        (iterations as f64 / seconds, result.elapsed_ms)
                    }
                    Err(_) => (0.0, 0.0),
                },
            )?;
            completed_units += 1.0;
            if workload.arg == "module_load" {
                load_check = Some(serde_json::json!({
                    "iterations": iterations, "checksum": expected_checksum,
                }));
            }

            if mismatched {
                warnings.extend(outcome.warnings);
                let warning = Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "`{}` produced a different checksum between repetitions, so the work \
                         performed was not the work measured. The metric is withheld.",
                        workload.key
                    ),
                    metric_key: Some(workload.key.to_string()),
                };
                reporter.warn(warning.clone());
                warnings.push(warning);
                continue;
            }

            runtime_exec::push_metric(
                &mut metrics,
                &mut warnings,
                spec.key,
                workload.label,
                spec.unit,
                spec.direction,
                outcome,
            );
        }

        // --- cold start -----------------------------------------------------
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let startup = invocation.repetitions(
            params,
            STARTUP.key,
            STARTUP.unit,
            completed_units,
            total_units,
            |_rep| invocation.cold_start(),
        )?;
        runtime_exec::push_metric(
            &mut metrics,
            &mut warnings,
            STARTUP.key,
            "Process and V8 cold start",
            STARTUP.unit,
            STARTUP.direction,
            startup,
        );

        // --- variance sweep -------------------------------------------------
        for metric in &metrics {
            if let Some(cv) = metric.summary.cv {
                if metric.summary.is_unstable(self.manifest.stability_cv_bound) {
                    let warning = Warning {
                        code: WarningCode::HighVariance,
                        message: format!(
                            "`{}` varied by {:.0}% across repetitions, above this module's {:.0}% \
                             bound. Each repetition is its own process, so this usually means the \
                             machine was doing something else at the same time.",
                            metric.key,
                            cv * 100.0,
                            self.manifest.stability_cv_bound * 100.0
                        ),
                        metric_key: Some(metric.key.clone()),
                    };
                    reporter.warn(warning.clone());
                    warnings.push(warning);
                }
            }
        }

        let mut context = serde_json::Map::new();
        context.insert("workload_version".into(), VERSION.into());
        context.insert(
            "build_target".into(),
            format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS).into(),
        );
        context.insert(
            "node".into(),
            serde_json::json!({
                "path": interpreter.reported_path(),
                "version": description.get("version"),
                "v8": description.get("v8"),
                "uv": description.get("uv"),
                "arch": description.get("arch"),
                "jitless": description.get("jitless"),
                "pointer_compression": description.get("pointer_compression"),
                "uv_threadpool_size": description.get("uv_threadpool_size"),
                "heap_size_limit_bytes": description.get("heap_size_limit_bytes"),
            }),
        );
        if let Some(budget) = file_budget {
            context.insert("async_fileio".into(), budget);
        }
        context.insert("peak_node_heap_bytes".into(), peak_heap.into());
        context.insert("module_tree_size".into(), serde_json::json!(64));
        if let Some(check) = load_check {
            context.insert("module_load_check".into(), check);
        }
        context.insert(
            "dependency_install".into(),
            "not performed; module.load generates its own tree, so package download is \
             structurally absent rather than subtracted"
                .into(),
        );
        context.insert(
            "refused_interpreters".into(),
            serde_json::json!(rejections
                .iter()
                .map(|r| format!("{}: {}", r.path.display(), r.reason))
                .collect::<Vec<_>>()),
        );

        Ok(ModuleOutput {
            metrics,
            warnings,
            context,
        })
    }
}

impl BenchmarkModule for NodeRuntime {
    fn estimated_peak_memory_bytes(&self, _params: &ModuleParams) -> u64 {
        // One interpreter, including V8, libuv and generated module objects.
        // This is an admission estimate, not a limit on the V8 heap.
        256 << 20
    }

    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    fn estimated_duration_s(&self, params: &ModuleParams) -> u64 {
        let reps = u64::from(params.warmup_reps + params.measured_reps);
        let units = WORKLOADS.len() as u64 + 1;
        // 250 ms of process overhead per repetition: Node cold start is 30-60 ms
        // on an idle machine and routinely far more on a loaded shared host,
        // `startup.cold` pays it eight times per repetition, and calibration
        // spends a handful of spawns per workload.
        let per_rep_ms = params.target_rep_ms + 250;
        (reps * units * per_rep_ms / 1000) + 10
    }

    fn estimated_write_volume_bytes(&self, params: &ModuleParams) -> u64 {
        // Every file-I/O probe together costs less than three invocations at
        // the cap. Also count the script and the 64-file source tree written
        // once per module.load probe (1 to 2^24, >= doubling) and repetition.
        let reps = u64::from(params.warmup_reps) + u64::from(params.measured_reps);
        (reps + 3) * FILE_BYTES * FILE_OPS + (reps + 25) * MODULE_TREE_LIMIT + BENCH_JS.len() as u64
    }
    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let (interpreter, rejections) = runtime_exec::discover(NODE_CANDIDATES);
        let Some(interpreter) = interpreter else {
            let refused = rejections
                .iter()
                .map(|r| format!("{} ({})", r.path.display(), r.reason))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ModuleError::Precondition(if refused.is_empty() {
                "no Node.js binary was found at any allow-listed path. Version-manager installs \
                 (nvm, fnm, volta, asdf) live under $HOME and are deliberately not searched: they \
                 are owned by an ordinary user, and a benchmark running as root must not execute \
                 a binary that user can rewrite."
                    .into()
            } else {
                format!(
                    "a Node.js binary exists but was refused as unsafe to execute: {refused}. The \
                     binary and every directory above it must be owned by root and writable only \
                     by root - see docs/THREAT-MODEL.md, T-EXEC."
                )
            }));
        };
        self.measure(&interpreter, &rejections, params, reporter)
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::module::NullReporter;
    use darcbench_protocol::{Direction, Profile};

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-node-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The scratch guard refuses a directory anyone else can write, and
        // `temp_dir()` inherits the umask - so the test makes it look like the
        // real thing rather than working around the guard.
        std::fs::set_permissions(
            &dir,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        )
        .unwrap();
        dir
    }

    fn fast_params(dir: std::path::PathBuf) -> ModuleParams {
        let mut params = ModuleParams::for_profile(Profile::Quick);
        params.warmup_reps = 0;
        params.measured_reps = 3;
        params.target_rep_ms = 40;
        params.with_scratch_dir(dir)
    }

    #[test]
    fn module_id_constant_satisfies_the_grammar() {
        assert!(ModuleId::new(MODULE_ID).is_ok());
        assert_eq!(NodeRuntime::new().manifest().id.as_str(), MODULE_ID);
    }

    #[test]
    fn manifest_is_well_formed() {
        let module = NodeRuntime::new();
        let manifest = module.manifest();
        let published: serde_json::Value =
            serde_json::from_str(include_str!("../../../benchmarks/web/node.runtime.json"))
                .unwrap();
        let compiled = serde_json::to_value(manifest).unwrap();
        for key in [
            "id",
            "version",
            "cleanup",
            "stability_cv_bound",
            "validation",
            "comparability",
        ] {
            assert_eq!(published[key], compiled[key], "manifest mismatch in {key}");
        }
        assert_eq!(manifest.version, VERSION);
        assert_eq!(manifest.safety_class, SafetyClass::ProvisionsServices);
        assert_eq!(manifest.max_network_bytes, 0, "nothing is downloaded");
        assert!(manifest.max_bytes_written > 0);
        assert!(!manifest.dependencies.is_empty());
        assert!(manifest.stability_cv_bound > 0.0);
        for field in ["node.version", "node.v8", "node.jitless"] {
            assert!(
                manifest.comparability.iter().any(|c| c == field),
                "`{field}` must be a comparability key"
            );
        }
        // The methodology's rule about dependency installation must be visible
        // to a reader of the bundle, not only to a reader of the source.
        let text = manifest.limitations.join(" ");
        assert!(text.contains("Dependency installation"));
        assert!(
            text.contains("nvm"),
            "the version-manager refusal is a real gap"
        );
    }

    #[test]
    fn file_budget_includes_the_search_warmups_and_generated_sources() {
        let module = NodeRuntime::new();
        for profile in [
            Profile::Quick,
            Profile::Standard,
            Profile::Deep,
            Profile::WebOnly,
        ] {
            let params = ModuleParams::for_profile(profile);
            let total = module.estimated_write_volume_bytes(&params);
            let reps = u64::from(params.warmup_reps + params.measured_reps);
            assert_eq!(
                total,
                ((reps + 3) << 25) + ((reps + 25) << 16) + BENCH_JS.len() as u64
            );
            assert!(total <= 548 << 20);
        }
    }

    #[test]
    fn every_allow_listed_path_is_absolute_and_unique() {
        let unique: std::collections::BTreeSet<&&str> = NODE_CANDIDATES.iter().collect();
        assert_eq!(unique.len(), NODE_CANDIDATES.len(), "duplicate candidate");
        for candidate in NODE_CANDIDATES {
            assert!(candidate.starts_with('/'), "`{candidate}` is not absolute");
            assert!(!candidate.contains(".."), "`{candidate}` contains ..");
            // A version-manager path would be under a home directory, which is
            // not a fixed location and is user-owned.
            assert!(
                !candidate.contains(".nvm") && !candidate.contains("$HOME"),
                "`{candidate}` is not a fixed, system-owned path"
            );
        }
    }

    #[test]
    fn the_embedded_script_is_self_contained_and_installs_nothing() {
        assert!(BENCH_JS.contains("'use strict'"));
        assert!(BENCH_JS.contains("hrtime"), "timing must be monotonic");
        // The methodology's rule, enforced rather than promised: nothing here
        // may reach the network or a package manager.
        for forbidden in [
            "child_process",
            "npm",
            "node:http",
            "node:https",
            "node:net",
            "fetch(",
            "eval(",
            "process.env.",
        ] {
            assert!(
                !BENCH_JS.contains(forbidden),
                "the workload script must not use `{forbidden}`"
            );
        }
        for workload in WORKLOADS {
            assert!(
                BENCH_JS.contains(&format!("case '{}'", workload.arg)),
                "the script implements no `{}` workload",
                workload.arg
            );
        }
    }

    #[test]
    fn metric_keys_are_unique_and_in_the_reference_alphabet() {
        let keys: Vec<_> = metric_specs().iter().map(|s| s.key).collect();
        let unique: std::collections::BTreeSet<&&str> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
        for key in &keys {
            assert!(key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_'));
        }
    }

    /// A machine whose only Node is user-owned must refuse it and say why,
    /// rather than executing it or reporting an empty result.
    #[test]
    fn an_unsafe_node_is_refused_with_a_reason_rather_than_executed() {
        let (chosen, rejections) = runtime_exec::discover(NODE_CANDIDATES);
        if chosen.is_some() {
            // This host has a root-owned Node, so the negative path does not
            // arise here; `runtime_exec`'s own tests cover the check.
            return;
        }
        if rejections.is_empty() {
            // No Node at all: also a valid state, covered by the precondition
            // text asserted below.
        }
        let dir = scratch("unsafe");
        let error = NodeRuntime::new()
            .run(&fast_params(dir.clone()), &NullReporter::default())
            .expect_err("an unsafe or absent Node cannot produce a measurement");
        let message = error.to_string();
        assert!(matches!(error, ModuleError::Precondition(_)), "{error:?}");
        assert!(
            message.contains("T-EXEC") || message.contains("nvm"),
            "the refusal must explain itself: {message}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Even a test must never run a binary rejected by discovery.
    #[test]
    fn a_full_run_measures_every_workload_and_discloses_the_runtime() {
        if runtime_exec::discover(NODE_CANDIDATES).0.is_none() {
            return;
        }
        let dir = scratch("full");
        let output = NodeRuntime::new()
            .run(&fast_params(dir.clone()), &NullReporter::default())
            .expect("a host with a safe Node must produce a measurement");
        for workload in WORKLOADS {
            let metric = output
                .metric(workload.key)
                .unwrap_or_else(|| panic!("missing `{}`", workload.key));
            assert!(metric.value > 0.0, "{}: {}", workload.key, metric.value);
            assert_eq!(metric.unit, "ops/s");
            assert_eq!(metric.direction, Direction::HigherIsBetter);
        }
        let startup = output.metric("startup.cold").expect("startup.cold");
        assert_eq!(startup.direction, Direction::LowerIsBetter);
        assert!(startup.value > 0.0);

        let check = &output.context["module_load_check"];
        let iterations = check["iterations"].as_u64().unwrap();
        assert!(iterations > 0);
        assert_eq!(check["checksum"], iterations * 64 * 48);
        let io = &output.context["async_fileio"];
        assert!((1..=8192).contains(&io["iterations_per_rep"].as_u64().unwrap()));
        assert!(io["planned_payload_bytes"].as_u64().unwrap() <= (6 << 25));
        let node = &output.context["node"];
        let path = node["path"].as_str().unwrap();
        assert!(path.starts_with('/') || path == "[redacted]");
        assert!(!node["version"].as_str().unwrap().is_empty());
        assert!(!node["v8"].as_str().unwrap().is_empty());
        assert_eq!(node["jitless"], false);
        assert_eq!(output.context["module_tree_size"], 64);

        // Everything the workload generated is gone, script included.
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_is_honoured() {
        let dir = scratch("cancel");
        let reporter = NullReporter::default();
        reporter.cancel();
        let error = NodeRuntime::new()
            .run(&fast_params(dir.clone()), &reporter)
            .expect_err("a cancelled module must not return a measurement");
        assert!(matches!(error, ModuleError::Cancelled), "{error:?}");
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
