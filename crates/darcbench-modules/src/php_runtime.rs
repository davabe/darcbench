//! `php.runtime` - the Phase 3 PHP module.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `json.encode` | ops/s | Building a response body: where every API request ends |
//! | `json.decode` | ops/s | Reading a request body or a cached blob |
//! | `array.ops` | ops/s | Sorting, filtering and looking up: every listing page |
//! | `template.render` | ops/s | Concatenating a page, which is what templates compile to |
//! | `hash.sha256` | ops/s | Sessions, ETags, cache keys, integrity checks |
//! | `hash.password` | ops/s | A login: the most expensive thing a page does per user |
//! | `startup.cold` | ms | Interpreter start and script compile, per request without a warm cache |
//!
//! Framework-free, as the roadmap specifies. A framework benchmark measures the
//! framework's authors; what a hosting buyer needs is what *this machine* does
//! with the handful of things every PHP application actually spends its time on.
//!
//! # It measures the operator's PHP, and that is the point
//!
//! Unlike `web.static`, whose origin is DARCBench's own so that two machines are
//! compared under the same server, this module executes the interpreter the
//! operator installed. It could not do otherwise, since DARCBench does not ship
//! a PHP, and it should not: "how will my site run here" is a question about the
//! PHP that is on the machine, with the extensions and limits that host set.
//!
//! The cost is that comparability is conditional, so every run discloses the
//! interpreter path, version, SAPI, OPcache state and memory limit, and those
//! fields are in the manifest's `comparability` list. Two PHP results from
//! differently configured interpreters are not comparable, and the comparison
//! layer must be able to refuse on evidence rather than on trust.
//!
//! # Executing a discovered binary
//!
//! This is the first module to do it, and it is the reason
//! [ADR-0013](../../../docs/adr/0013-executing-a-discovered-runtime.md) and
//! `docs/THREAT-MODEL.md` T-EXEC exist. The mechanics - a compile-time path
//! allow-list, a safe-path check on the binary and every ancestor directory,
//! fixed argv, no shell, a cleared environment and a hard timeout - live in
//! [`crate::runtime_exec`], which is where to read about why each is necessary.
//!
//! # What it deliberately does not measure
//!
//! - **OPcache's effect.** It is *disclosed*, not measured, which is what the
//!   methodology asks for. A framework-free single-file workload compiles once
//!   and then runs a loop, so an opcode cache barely touches it; publishing a
//!   with/without comparison from this workload would put a number on something
//!   the workload cannot see. It becomes measurable with the multi-file
//!   application workloads in Phase 4.
//! - **FPM, worker counts and pool behaviour.** Those are properties of a
//!   configuration this module refuses to touch (T-CONFIG). The SAPI actually
//!   measured is recorded so nobody reads a CLI number as an FPM one.
//! - **Anything about a PHP that is not on the machine.** No PHP means the
//!   module fails with a stated precondition rather than reporting zeroes.

use std::time::Duration;

use crate::registry::MetricSpec;
use darcbench_protocol::metrics::{Warning, WarningCode};
use darcbench_protocol::ModuleId;

use crate::harness::try_calibrate_with;
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPolicy, SafetyClass,
};
use crate::runtime_exec::{self, ScriptFile};

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "2.0.0";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "php.runtime";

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
///
/// Embedded rather than installed, so the agent stays one file that is copied
/// to a server and run - and so that nothing on the machine can substitute the
/// script the interpreter is given.
const BENCH_PHP: &str = include_str!("../php/bench.php");

/// Name the script is written under, inside the agent's own scratch directory.
///
/// A compile-time constant appended to an already-validated `StatePath`. There
/// is no string from any caller anywhere in this path.
const SCRIPT_NAME: &str = "darcbench-php-bench.php";

/// Where a PHP CLI binary may be executed from.
///
/// A compile-time allow-list, for the same reason `network.transfer`'s endpoint
/// table is one: `$PATH` is environment, and a benchmark that executes whatever
/// `php` resolves to executes whatever the environment says. See T-EXEC.
///
/// Ordered so an unversioned PHP wins over a versioned one, and a
/// panel-managed PHP is used only when there is no unversioned one - a Plesk or
/// cPanel host has both, and the unversioned path is the one the operator's
/// sites are most likely served by.
///
/// `/usr/local/bin` comes before `/usr/bin` because that is the order a default
/// `$PATH` uses: a source-built or hand-installed PHP there is what `php`
/// actually resolves to for the operator's own cron and shell, so measuring the
/// distro one instead would measure an interpreter nothing on the machine runs.
///
/// Every entry still has to pass the safe-path check before it is used, and
/// every entry that fails is reported whether or not it was reached first.
const PHP_CANDIDATES: &[&str] = &[
    "/usr/local/bin/php",
    "/usr/bin/php",
    "/usr/bin/php8.4",
    "/usr/bin/php8.3",
    "/usr/bin/php8.2",
    "/usr/bin/php8.1",
    "/usr/bin/php8.0",
    "/usr/bin/php7.4",
    // Panel-managed and alternative SAPIs, which is what a large share of this
    // market actually runs.
    "/opt/plesk/php/8.3/bin/php",
    "/opt/plesk/php/8.2/bin/php",
    "/opt/plesk/php/8.1/bin/php",
    "/opt/cpanel/ea-php83/root/usr/bin/php",
    "/opt/cpanel/ea-php82/root/usr/bin/php",
    "/opt/cpanel/ea-php81/root/usr/bin/php",
    "/usr/local/lsws/lsphp83/bin/php",
    "/usr/local/lsws/lsphp82/bin/php",
    // CloudLinux, which is a large share of the reseller hosting this product
    // is aimed at, and Remi, which is how most RHEL-family hosts get a current
    // PHP at all.
    "/opt/alt/php83/usr/bin/php",
    "/opt/alt/php82/usr/bin/php",
    "/opt/alt/php81/usr/bin/php",
    "/opt/remi/php83/root/usr/bin/php",
    "/opt/remi/php82/root/usr/bin/php",
];

/// Longest a single workload invocation may take before it is killed.
///
/// Generous, because `hash.password` at bcrypt cost 8 is deliberately expensive
/// and a slow machine is the case this module exists to detect. A benchmark
/// that hangs is still worse than one that fails.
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
        arg: "json_encode",
        key: "json.encode",
        label: "JSON encode",
    },
    Workload {
        arg: "json_decode",
        key: "json.decode",
        label: "JSON decode",
    },
    Workload {
        arg: "array_ops",
        key: "array.ops",
        label: "Array sort, filter and lookup",
    },
    Workload {
        arg: "string_template",
        key: "template.render",
        label: "HTML fragment assembly",
    },
    Workload {
        arg: "hash_general",
        key: "hash.sha256",
        label: "SHA-256 hashing",
    },
    Workload {
        arg: "hash_password",
        key: "hash.password",
        label: "Password hashing (bcrypt cost 8)",
    },
];

/// One `{"kind":"measure",...}` line from the script.
#[derive(Debug, serde::Deserialize)]
struct Measurement {
    elapsed_ms: f64,
    checksum: i64,
    #[serde(default)]
    peak_memory_bytes: u64,
}

/// A scheduling pause on an early probe can make a single operation look
/// expensive enough to end calibration. Only confirm a batch that would
/// end the search. Keep every timer in order, including the disputed ones.
fn calibrate(
    target_ms: u64,
    reporter: &dyn ModuleReporter,
    mut measure: impl FnMut(u64) -> Result<f64, ModuleError>,
) -> Result<(u64, serde_json::Value), ModuleError> {
    let threshold = target_ms as f64 / 4.0;
    let mut probes = Vec::new();
    let iterations = try_calibrate_with(target_ms, reporter, |n| {
        let mut sample = || {
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            let ms = measure(n)?;
            if !ms.is_finite() || ms <= 0.0 {
                return Err(ModuleError::Workload(
                    "invalid PHP calibration timer".into(),
                ));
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
        probes.push(serde_json::json!({"iterations":n, "elapsed_ms":times}));
        Ok(elapsed)
    })?;
    Ok((
        iterations,
        serde_json::json!({
            "iterations_per_rep":iterations, "probes":probes
        }),
    ))
}

pub struct PhpRuntime {
    manifest: ModuleManifest,
}

impl Default for PhpRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PhpRuntime {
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
                title: "PHP runtime".into(),
                purpose: "Measure how fast this machine runs PHP: JSON, arrays, templating, \
                          hashing and interpreter start-up, against the interpreter the operator \
                          installed, with its version, SAPI and OPcache state disclosed."
                    .into(),
                // It runs a program it did not build. Nothing weaker describes
                // that honestly, and the class is what drives preflight's risk
                // classification and the operator's consent.
                repetition_policy: RepetitionPolicy::Profiled,
                safety_class: SafetyClass::ProvisionsServices,
                dependencies: vec!["a PHP CLI binary at an allow-listed, root-owned path".into()],
                // One small script, rewritten each run.
                max_bytes_written: 64 * 1024,
                max_network_bytes: 0,
                cleanup: "Each invocation of the module owns a private scratch directory. The agent \
                          stops the runtime process group and removes the directory on return, error \
                          or cancellation. A process abort or power loss can leave a private directory \
                          that subsequent runs never reuse."
                    .into(),
                validation: vec![
                    "Repeat the first probe reaching one quarter of the target. If the second \
                     is shorter than that threshold or the times differ by more than a factor \
                     of two, use the median of three. Otherwise use their mean. Record every \
                     probe and keep the selected batch fixed for all repetitions."
                        .into(),
                    "The interpreter must be at an allow-listed path that is root-owned and \
                     writable only by root, along with every directory above it. A PHP that fails \
                     that check is refused and the reason is reported."
                        .into(),
                    "Every repetition must match the first checksum. Each bcrypt probe and \
                     measured batch must also encode cost 08 and a 60-byte hash. The signed \
                     context records the batch size and checksum for a reported bcrypt rate."
                        .into(),
                    "Every metric needs at least three successful repetitions; below that it is \
                     withheld rather than reported from noise."
                        .into(),
                    "A debug or ZTS build of PHP is disclosed and degrades the result: neither is \
                     comparable with the ordinary NTS release build a host serves sites from."
                        .into(),
                ],
                limitations: vec![
                    "This measures the PHP the operator installed, so results are comparable only \
                     between machines running the same major version, SAPI and OPcache state. \
                     Those fields are recorded in every bundle for exactly that reason."
                        .into(),
                    "The CLI SAPI is what gets measured, because it is the only one that can be \
                     invoked without touching the operator's web server configuration. An FPM \
                     pool differs in worker model and usually in OPcache state; the SAPI actually \
                     used is recorded so nobody reads one as the other."
                        .into(),
                    "OPcache is disclosed, not measured. A framework-free single-file workload \
                     compiles once and then loops, so an opcode cache barely touches it - putting \
                     a number on it here would put a number on something this workload cannot \
                     see. It becomes measurable with the multi-file application workloads in \
                     Phase 4."
                        .into(),
                    "Password hashing is pinned to bcrypt cost 8 rather than the runtime's \
                     default. bcrypt cost is exponential, so comparing a cost-10 machine against \
                     a cost-12 one would compare the configurations rather than the machines."
                        .into(),
                    "`startup.cold` times eight sequential PHP launches including process creation, exit observation, output collection and validation. Compare runs with the same exit wait method.".into(),
                ],
                comparability: vec![
                    "module.version".into(),
                    "agent.build_target".into(),
                    "php.version".into(),
                    "php.sapi".into(),
                    "php.opcache_enabled".into(),
                    "php.zts".into(),
                    "startup_wait_method".into(),
                ],
                // The methodology's `web.*` row: warn above 0.20. An
                // interpreter benchmark is steadier than an HTTP one, but it is
                // a process-per-repetition measurement, so it inherits the
                // scheduler's noise on a busy machine.
                stability_cv_bound: 0.20,
            },
        }
    }
}

impl BenchmarkModule for PhpRuntime {
    fn estimated_peak_memory_bytes(&self, _params: &ModuleParams) -> u64 {
        // One CLI interpreter at a time. Allow headroom for loaded extensions.
        // The host's own PHP configuration is outside the agent's control.
        128 << 20
    }

    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    fn estimated_duration_s(&self, params: &ModuleParams) -> u64 {
        runtime_exec::estimated_seconds(params, WORKLOADS.len(), 2)
    }

    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let (interpreter, rejections) = runtime_exec::discover(PHP_CANDIDATES);
        let Some(interpreter) = interpreter else {
            let refused = rejections
                .iter()
                .map(|r| format!("{} ({})", r.path.display(), r.reason))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ModuleError::Precondition(if refused.is_empty() {
                "no PHP CLI binary was found at any allow-listed path. This module measures the \
                 PHP the machine actually has; there is nothing to measure here, and reporting \
                 zeroes would be worse than saying so."
                    .into()
            } else {
                format!(
                    "a PHP binary exists but was refused as unsafe to execute: {refused}. The \
                     binary and every directory above it must be owned by root and writable only \
                     by root - see docs/THREAT-MODEL.md, T-EXEC."
                )
            }));
        };

        let scratch = params.scratch_dir.as_ref().ok_or_else(|| {
            ModuleError::Precondition(
                "no scratch directory was provided, and this module will not choose one of its \
                 own"
                .into(),
            )
        })?;
        let script = ScriptFile::write(scratch, SCRIPT_NAME, BENCH_PHP)?;
        let invocation =
            runtime_exec::Invocation::new(&interpreter, &script, INVOCATION_TIMEOUT, reporter);
        let description = invocation.describe(
            &["version", "sapi", "opcache_jit", "memory_limit"],
            &["opcache_enabled", "opcache_loaded", "zts", "debug_build"],
        )?;
        let mut warnings = Vec::new();
        for (rejected, reason) in rejections
            .iter()
            .map(|r| (r.path.display().to_string(), &r.reason))
        {
            warnings.push(Warning {
                code: WarningCode::Informational,
                message: format!(
                    "A PHP binary at `{rejected}` was not used because it {reason}. This is worth \
                     looking at independently of the benchmark: a binary a non-root user can \
                     replace is a privilege-escalation path on any machine that runs it as root."
                ),
                metric_key: None,
            });
        }
        // A debug or thread-safe build is several times slower than the release
        // NTS build a host serves sites from, so a comparison against one is
        // meaningless and the result says so rather than looking merely poor.
        let flag = |key: &str| {
            description
                .get(key)
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        };
        for (key, what) in [
            ("debug_build", "a debug build"),
            ("zts", "a thread-safe (ZTS) build"),
        ] {
            if flag(key) {
                let warning = Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "This is {what} of PHP. It is several times slower than the ordinary NTS \
                         release build a host serves sites from, so these numbers describe this \
                         interpreter rather than this machine."
                    ),
                    metric_key: None,
                };
                reporter.warn(warning.clone());
                warnings.push(warning);
            }
        }

        // --- workloads ------------------------------------------------------
        let total_units = WORKLOADS.len() as f64 + 1.0;
        let mut completed_units = 0.0;
        let mut metrics = Vec::new();
        let mut peak_memory = 0u64;
        let mut password_check = None;
        let mut calibration = serde_json::Map::new();

        for workload in WORKLOADS {
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }

            let measure = |iterations: u64| -> Result<Measurement, ModuleError> {
                let measurement: Measurement = invocation.measure(workload.arg, iterations)?;
                // The script folds the length and both cost digits into the
                // checksum. A consistently wrong cost can still be repeatable.
                if workload.arg == "hash_password"
                    && measurement.checksum
                        != iterations as i64 * (60 + 256 * i64::from(b'0') + i64::from(b'8'))
                {
                    return Err(ModuleError::Workload(
                        "unexpected bcrypt cost or hash length".into(),
                    ));
                }
                Ok(measurement)
            };
            // Calibrated on the script's *internal* elapsed time, so process
            // start-up does not enter the search. Otherwise a machine with a
            // slow fork would be calibrated to do less work per repetition and
            // then be reported as slow at PHP, which is a different claim.
            let (iterations, trace) = calibrate(params.target_rep_ms, reporter, |n| {
                measure(n).map(|result| result.elapsed_ms)
            })?;
            calibration.insert(workload.key.to_owned(), trace);
            // The first repetition's checksum is the reference. A later one
            // that differs means the work performed was not the work measured.
            let mut expected_checksum: Option<i64> = None;
            let mut mismatched = false;
            let spec = workload.metric();
            let outcome = invocation.repetitions(
                params,
                spec.key,
                spec.unit,
                completed_units,
                total_units,
                |_rep| match measure(iterations) {
                    Ok(result) => {
                        match expected_checksum {
                            None => expected_checksum = Some(result.checksum),
                            Some(expected) if expected != result.checksum => mismatched = true,
                            Some(_) => {}
                        }
                        peak_memory = peak_memory.max(result.peak_memory_bytes);
                        let seconds = (result.elapsed_ms / 1000.0).max(f64::MIN_POSITIVE);
                        (iterations as f64 / seconds, result.elapsed_ms)
                    }
                    // A failed invocation is not a rate. Zero is filtered out
                    // below and the metric is withheld if too few survive.
                    Err(_) => (0.0, 0.0),
                },
            )?;
            completed_units += 1.0;
            if workload.arg == "hash_password" {
                password_check = Some(serde_json::json!({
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
        //
        // Timed from the outside, because process creation is part of what a
        // request without a warm worker pays and the script cannot see it.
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
            "Interpreter cold start",
            STARTUP.unit,
            STARTUP.direction,
            startup,
        );

        // --- variance sweep -------------------------------------------------
        //
        // Over the finished list rather than at each construction site, for the
        // reason `network.transfer` records: a check inside one of two
        // construction paths made the manifest's promise true for some metrics
        // and false for others.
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
        invocation.record_startup_wait(&mut context, &mut warnings);
        context.insert(
            "build_target".into(),
            format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS).into(),
        );
        context.insert(
            "php".into(),
            serde_json::json!({
                "path": interpreter.reported_path(),
                "version": description.get("version"),
                "sapi": description.get("sapi"),
                "opcache_loaded": description.get("opcache_loaded"),
                "opcache_enabled": description.get("opcache_enabled"),
                "opcache_jit": description.get("opcache_jit"),
                "memory_limit": description.get("memory_limit"),
                "zts": description.get("zts"),
                "debug_build": description.get("debug_build"),
                "extensions": description.get("extensions"),
            }),
        );
        context.insert("peak_php_memory_bytes".into(), peak_memory.into());
        context.insert("calibration".into(), calibration.into());
        context.insert("bcrypt_cost".into(), serde_json::json!(8));
        if let Some(check) = password_check {
            context.insert("bcrypt_check".into(), check);
        }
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

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::module::NullReporter;
    use darcbench_protocol::{Direction, Profile};

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-php-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The scratch guard refuses a directory anyone else can write, and
        // `temp_dir()` inherits the umask - so the test makes it look like the
        // real thing rather than working around the guard.
        //
        // Without this the suite passes under umask 022 and fails under umask
        // 002, which is the default on Debian and Ubuntu with user-private
        // groups. `node_runtime.rs` already carried the fix; this twin did not,
        // so the failure looked like a broken guard rather than a test that
        // built its own fixture wrong.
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
        assert_eq!(PhpRuntime::new().manifest().id.as_str(), MODULE_ID);
    }

    #[test]
    fn manifest_is_well_formed() {
        let module = PhpRuntime::new();
        let manifest = module.manifest();
        let published: serde_json::Value =
            serde_json::from_str(include_str!("../../../benchmarks/web/php.runtime.json")).unwrap();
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
        assert_eq!(manifest.max_network_bytes, 0);
        assert!(manifest.max_bytes_written > 0, "it writes its own script");
        assert!(
            !manifest.dependencies.is_empty(),
            "PHP is a real dependency"
        );
        assert!(!manifest.limitations.is_empty());
        assert!(!manifest.validation.is_empty());
        assert!(manifest.stability_cv_bound > 0.0);
        // Comparability must name the runtime facts, or two incomparable PHP
        // results would be compared without anything noticing.
        for field in ["php.version", "php.sapi", "php.opcache_enabled"] {
            assert!(
                manifest.comparability.iter().any(|c| c == field),
                "`{field}` must be a comparability key"
            );
        }
    }

    /// Every candidate is an absolute path. A relative one would be resolved
    /// against the working directory, which is not a security boundary.
    #[test]
    fn every_allow_listed_path_is_absolute_and_unique() {
        let unique: std::collections::BTreeSet<&&str> = PHP_CANDIDATES.iter().collect();
        assert_eq!(unique.len(), PHP_CANDIDATES.len(), "duplicate candidate");
        for candidate in PHP_CANDIDATES {
            assert!(
                candidate.starts_with('/'),
                "`{candidate}` is not an absolute path"
            );
            assert!(!candidate.contains(".."), "`{candidate}` contains ..");
        }
    }

    /// The script must be a complete, self-contained PHP program, and it must
    /// not have acquired anything that reads the environment or the filesystem.
    #[test]
    fn the_embedded_script_is_self_contained() {
        assert!(BENCH_PHP.starts_with("<?php"));
        assert!(BENCH_PHP.contains("hrtime"), "timing must be monotonic");
        for forbidden in [
            "getenv(",
            "exec(",
            "shell_exec",
            "system(",
            "passthru",
            "file_get_contents",
            "include ",
            "require ",
        ] {
            assert!(
                !BENCH_PHP.contains(forbidden),
                "the workload script must not use `{forbidden}`"
            );
        }
        for workload in WORKLOADS {
            assert!(
                BENCH_PHP.contains(&format!("case '{}'", workload.arg)),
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

    /// The script is removed however the module leaves, which is what makes the
    /// manifest's cleanup promise hold on the error paths too.
    #[test]
    fn the_workload_script_does_not_survive_the_module() {
        let dir = scratch("cleanup");
        let path = {
            let script = ScriptFile::write(&dir, SCRIPT_NAME, BENCH_PHP).unwrap();
            assert!(script.path.exists());
            assert!(script.path.starts_with(&dir));
            script.path.clone()
        };
        assert!(!path.exists(), "the script must not outlive the module");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A machine with no PHP must say so, not report zeroes.
    #[test]
    fn a_machine_without_php_fails_with_a_stated_reason() {
        let (found, _) = runtime_exec::discover(PHP_CANDIDATES);
        if found.is_some() {
            // This host has PHP; the negative path is covered by the unit test
            // on `discover` itself, and asserting it here would need the
            // interpreter to be removed.
            return;
        }
        let dir = scratch("nophp");
        let error = PhpRuntime::new()
            .run(&fast_params(dir.clone()), &NullReporter::default())
            .expect_err("a machine without PHP cannot produce a PHP measurement");
        assert!(matches!(error, ModuleError::Precondition(_)), "{error:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The full path, when this host has a PHP to run it against.
    #[test]
    fn an_isolated_pause_does_not_decide_the_php_batch() {
        let reporter = NullReporter::default();
        let mut first = true;
        let mut probe = |n: u64| {
            let pause = if std::mem::take(&mut first) {
                1000.0
            } else {
                0.0
            };
            Ok(n as f64 * 5.0 + pause)
        };
        let previous = try_calibrate_with(200, &reporter, &mut probe).unwrap();
        assert_eq!(previous, 1);
        let mut times = [1005., 5., 5., 50., 50.].into_iter();
        let (n, trace) = calibrate(200, &reporter, |_| Ok(times.next().unwrap())).unwrap();
        assert_eq!(n, 40);
        assert_eq!(
            trace,
            serde_json::json!({
                "iterations_per_rep":40, "probes":[
                    {"iterations":1,"elapsed_ms":[1005.0,5.0,5.0]},
                    {"iterations":10,"elapsed_ms":[50.0,50.0]}
                ]
            })
        );
    }

    #[test]
    fn a_repeated_pause_holds_weight_and_a_second_opinion_is_cancellable() {
        let reporter = NullReporter::default();
        let mut times = [1005., 5., 1005.].into_iter();
        let (n, trace) = calibrate(200, &reporter, |_| Ok(times.next().unwrap())).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            trace["probes"][0]["elapsed_ms"].as_array().unwrap().len(),
            3
        );
        for ms in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(calibrate(200, &reporter, |_| Ok(ms)).is_err());
        }
        let mut calls = 0;
        let result = calibrate(200, &reporter, |_| {
            calls += 1;
            reporter.cancel();
            Ok(100.0)
        });
        assert!(matches!(result, Err(ModuleError::Cancelled)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_full_run_measures_every_workload_and_discloses_the_runtime() {
        let (found, _) = runtime_exec::discover(PHP_CANDIDATES);
        if found.is_none() {
            return;
        }
        let dir = scratch("full");
        let output = PhpRuntime::new()
            .run(&fast_params(dir.clone()), &NullReporter::default())
            .expect("a host with an allow-listed PHP must produce a measurement");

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

        let check = &output.context["bcrypt_check"];
        let iterations = check["iterations"].as_u64().unwrap();
        assert!(iterations > 0);
        assert_eq!(check["checksum"], iterations * (60 + 256 * 48 + 56));
        // Disclosure is part of the deliverable.
        let php = &output.context["php"];
        let path = php["path"].as_str().unwrap();
        assert!(path.starts_with('/') || path == "[redacted]");
        assert!(!php["version"].as_str().unwrap().is_empty());
        assert!(!php["sapi"].as_str().unwrap().is_empty());
        assert!(php.get("opcache_enabled").is_some());
        assert_eq!(output.context["bcrypt_cost"], 8);

        // And the script is gone.
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_is_honoured() {
        let dir = scratch("cancel");
        let reporter = NullReporter::default();
        reporter.cancel();
        let error = PhpRuntime::new()
            .run(&fast_params(dir.clone()), &reporter)
            .expect_err("a cancelled module must not return a measurement");
        assert!(matches!(error, ModuleError::Cancelled), "{error:?}");
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
