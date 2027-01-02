//! `deployment.container` - what a deploy costs on this machine.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `build.uncached` | s | A CI job with a cold cache: every layer rebuilt |
//! | `build.cached` | s | The same build with cache use enabled |
//! | `cache.speedup` | × | First build time divided by repeat time, including slowdowns |
//! | `image.save` | MiB/s | Writing an image out: `docker save`, a registry push's local half |
//! | `image.load` | MiB/s | Reimporting a local archive after removing the tag |
//!
//! # The base image is `scratch`, and that is what makes this module work
//!
//! Every other Phase 4 module is blocked on a digest that has to be resolved
//! against a real registry. This one is not, because it needs no base image at
//! all: the generated Dockerfile starts `FROM scratch` and copies files this
//! module wrote. Nothing is pulled, nothing is fetched, and the build runs with
//! `--network none` so it *cannot* be.
//!
//! That is not a workaround, it is the correct measurement. A build that
//! started `FROM node:22` would spend most of its time pulling and then
//! extracting somebody else's layers, so the number would be a network
//! measurement with a build attached - and `network.transfer` already measures
//! the network, directly, under a bounded transfer ceiling. What an operator
//! wants from *this* module is the machine's own contribution: reading a build
//! context, writing layers, committing them to the storage driver, and reading
//! them back.
//!
//! # Startup and health, and why they use a different image
//!
//! `startup.cold` and `health.to_serving` are the other half of the
//! deliverable, and they were declared absent for two commits because they need
//! an image with something *runnable* in it - which `scratch` is not.
//!
//! They now run BusyBox: 877 KB, one static multi-call binary, no init system
//! and nothing to warm up. That is not a compromise on the paragraph above, it
//! is the same argument applied to a different question. The build must not
//! start `FROM` a real base image because that would measure a registry. The
//! startup measurement must start from *something*, and the right something is
//! whatever contributes least of its own - so what is left is the machine
//! creating namespaces, mounting an overlay and execing a process.
//!
//! The build stays `FROM scratch` regardless. A base image now being available
//! is not a reason to put one in the build.
//!
//! # Where this writes, which is the one place a module writes to the host
//!
//! A build goes into the container runtime's storage, on a host filesystem the
//! operator chose. This module cannot put that on a tmpfs the way the database
//! modules put their data directories - the storage driver is configured
//! daemon-wide and is not this program's to change, and changing it would be
//! T-CONFIG.
//!
//! So it is bounded and disclosed instead: the generated context is a few
//! megabytes, `max_bytes_written` says so, the image carries this agent's
//! label, and cleanup is scoped to the generated tag. After a crash the
//! operator must verify which labelled resources may safely be removed.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::registry::MetricSpec;
use darcbench_protocol::deployment::{
    DeploymentTrace, HealthAttempt, HealthOutcome, LaunchPhase, Operation, Outcome,
};
use darcbench_protocol::metrics::{Metric, MetricSample, Warning, WarningCode};
use darcbench_protocol::stats::{outlier_indices, summarize, Summary};
use darcbench_protocol::ModuleId;

use crate::container::{ContainerError, Image, Runtime, Sandbox};
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPolicy, SafetyClass,
};
use crate::workloads::{SplitMix64, CORPUS_SEED};

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "3.1.0";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "deployment.container";

const UNCACHED: MetricSpec = MetricSpec::lower("build.uncached", "s");
const CACHED: MetricSpec = MetricSpec::lower("build.cached", "s");
const SPEEDUP: MetricSpec = MetricSpec::higher("cache.speedup", "x");
const IMAGE_SAVE: MetricSpec = MetricSpec::higher("image.save", "MiB/s");
const IMAGE_LOAD: MetricSpec = MetricSpec::higher("image.load", "MiB/s");
const STARTUP: MetricSpec = MetricSpec::lower("startup.cold", "ms");
const HEALTH: MetricSpec = MetricSpec::lower("health.to_serving", "ms");

pub(crate) fn metric_specs() -> Vec<MetricSpec> {
    vec![
        UNCACHED, CACHED, SPEEDUP, IMAGE_SAVE, IMAGE_LOAD, STARTUP, HEALTH,
    ]
}

/// Seed for the generated build context.
///
/// Derived from the shared [`CORPUS_SEED`] and salted, so this corpus is not
/// byte-identical to any other DARCBench corpus - two that shared a prefix
/// would compress differently in a way nobody would think to look for.
const CONTEXT_SEED: u64 = CORPUS_SEED ^ 0x0D0C_CE12;

/// Files in the generated build context.
///
/// Enough that layer creation and context transfer are real work rather than
/// rounding error, and spread over several `COPY` directives so the cached
/// build has more than one layer to hit.
const FILES_PER_LAYER: usize = 64;

/// How many `COPY` layers the Dockerfile has.
///
/// Six. A single-layer image would make the cached build a one-line cache hit
/// and tell an operator nothing about a real Dockerfile, which is a stack of
/// them. Six is enough that the cached path exercises the cache lookup
/// repeatedly and few enough that the uncached build stays inside the time
/// budget on a slow machine.
const LAYERS: usize = 6;

/// Bytes per generated file.
///
/// 48 KiB across 64 files per layer is about 3 MiB a layer and 18 MiB of
/// context. Big enough that the storage driver does real work committing it,
/// small enough that this is not a disk benchmark - `storage.mixed` is where
/// the disk is measured, and measuring it again here would put the same device
/// in two categories.
const FILE_BYTES: usize = 48 * 1024;

/// How long a build may take before it is killed.
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);

/// How long an image save or load may take.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(300);

/// The allow-list key for the base image the startup phases run.
pub(crate) const BASE_IMAGE_KEY: &str = "busybox";

/// Repetitions of the startup measurements.
///
/// **The builds are measured once and these are not, and the difference is the
/// point.** A build takes seconds, so one observation is dominated by the work
/// and a second uncached one would cost another minute for very little. A
/// container start takes a few hundred milliseconds, which is the same order as
/// whatever else the daemon happened to be doing at that instant - so a single
/// sample is mostly noise, and these are the only metrics in this module that
/// come with a distribution and a coefficient of variation rather than a bare
/// number.
///
/// Seven and five rather than one number for both: a start is cheaper than a
/// start-and-serve, so it can afford more.
const STARTUP_REPS: usize = 7;
const HEALTH_REPS: usize = 5;

/// How long one ephemeral container gets before it is killed.
const EPHEMERAL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a container gets to start serving before the sample is discarded.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Gap between HTTP attempts while waiting for the server to answer.
///
/// Two milliseconds, which is two orders finer than the tier's own readiness
/// cadence and affordable for exactly the reason that one is not: this is a
/// loopback connect that fails immediately, not a round trip to a daemon. It
/// bounds the quantisation of a ~300 ms measurement to under one percent.
const HEALTH_POLL: Duration = Duration::from_millis(2);

/// The command the health phase runs in the base image.
///
/// `httpd -f` stays in the foreground, which is what makes the container's
/// lifetime the server's lifetime. `-h /srv` points it at the tmpfs the tier
/// mounts, which is empty - see [`crate::container::ALLOWED_IMAGES`] for why an
/// empty document root is the right one.
const HEALTH_COMMAND: &[&str] = &["httpd", "-f", "-p", "8080", "-h", "/srv"];

// ---------------------------------------------------------------------------
// The build context
// ---------------------------------------------------------------------------

fn private_workspace(scratch: &Path, id: &str) -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    if !scratch.is_absolute() || !std::fs::symlink_metadata(scratch)?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "scratch must be an absolute directory",
        ));
    }
    let path = scratch.join(format!("deployment-{id}"));
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    Ok(path)
}

/// Writes a deterministic build context into `dir`.
///
/// Deterministic for the same reason the WordPress fixture is: two machines are
/// only comparable if they built the same thing, and a context generated from
/// the clock or from `/dev/urandom` would make every run's build a different
/// amount of work. The bytes are pseudo-random rather than a repeated pattern
/// so that a storage driver with compression cannot turn 18 MiB into nothing
/// and flatter the machine - the same argument `web_origin` makes about its
/// object bodies.
///
/// Returns the bytes generated. Archive rates use the actual tar length.
pub(crate) fn write_context(dir: &Path) -> Result<u64, std::io::Error> {
    std::fs::create_dir_all(dir)?;

    let mut rng = SplitMix64::new(CONTEXT_SEED);
    let mut total: u64 = 0;

    for layer in 0..LAYERS {
        let layer_dir = dir.join(format!("layer{layer}"));
        std::fs::create_dir_all(&layer_dir)?;
        for index in 0..FILES_PER_LAYER {
            let mut body = vec![0u8; FILE_BYTES];
            for chunk in body.chunks_mut(8) {
                let word = rng.next_u64().to_le_bytes();
                chunk.copy_from_slice(&word[..chunk.len()]);
            }
            std::fs::write(layer_dir.join(format!("asset{index}.bin")), &body)?;
            total += body.len() as u64;
        }
    }

    let dockerfile = dockerfile();
    std::fs::write(dir.join("Dockerfile"), dockerfile.as_bytes())?;
    total += dockerfile.len() as u64;
    Ok(total)
}

/// The generated Dockerfile.
///
/// `FROM scratch` on purpose - see the module documentation. There is no `RUN`
/// anywhere in it, which is not an omission: a `RUN` needs a shell, `scratch`
/// has none, and a Dockerfile that needed one would need a base image and would
/// put this module back under the same block as the rest of Phase 4.
fn dockerfile() -> String {
    let mut out = String::from(
        "# Generated by DARCBench. Deterministic build context; not a real application.\n\
         #\n\
         # FROM scratch, so nothing is pulled and the measurement is this machine's\n\
         # own contribution: reading a context, writing layers, committing them.\n\
         # A build starting FROM a real base image would mostly measure a registry.\n\
         FROM scratch\n",
    );
    for layer in 0..LAYERS {
        out.push_str(&format!("COPY layer{layer}/ /app/layer{layer}/\n"));
    }
    out
}

// ---------------------------------------------------------------------------
// The module
// ---------------------------------------------------------------------------

pub struct DeploymentContainer {
    manifest: ModuleManifest,
}

impl Default for DeploymentContainer {
    fn default() -> Self {
        Self::new()
    }
}

impl DeploymentContainer {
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
                title: "Container deployment".into(),
                purpose: "Measure local image builds with and without cache reuse enabled, archive export and reimport, fresh container starts and time to the expected HTTP response.".into(),
                repetition_policy: RepetitionPolicy::Fixed,
                safety_class: SafetyClass::ProvisionsServices,
                dependencies: vec![
                    crate::container::LIMITS_REQUIREMENT.into(),
                    "Docker on /var/run/docker.sock (Engine 28+ for published ports) or local Podman, with BusyBox for the startup and health phases preloaded by digest".into(),
                    "1 GiB of free memory for the startup and health containers, run one at a time".into(),
                    "96 MiB for the image store, 48 MiB for scratch and up to 32 MiB for staging, plus a 2 GiB reserve per filesystem"
                        .into(),
                ],
                max_bytes_written: crate::container::space::DEPLOYMENT.total(),
                max_network_bytes: 0,
                cleanup: "The module removes its containers, generated image tag, build context and archive, including on failure. After a crash or daemon outage, check the per-run label com.getdarc.darcbench.run and confirm the run has stopped before removing leftovers.".into(),
                validation: vec![
                    "Record attempts in order with elapsed nanoseconds, command outcomes, archive length and readiness poll results. Only successful operations with positive durations contribute to metrics.".into(),
                    "Retain every successful build time. Report the first time divided by the repeat time for every successful pair, including ratios below one.".into(),
                    "A startup metric needs a majority of its repetitions to have succeeded. \
                     Below that the machine is failing to start containers, which is a finding \
                     rather than a set of slow samples to average."
                        .into(),
                    "Any metric whose coefficient of variation exceeds the stability bound \
                     raises a warning and degrades the result."
                        .into(),
                ],
                limitations: vec![
                    "Missing BusyBox, unverified limits or an unsafe loopback publication withhold the affected startup metrics. The build and archive measurements remain available.".into(),
                    "An untimed limits probe starts the same local BusyBox image before startup and health. Every timed container is new. Image pages may already be cached.".into(),
                    "Startup and health are measured against BusyBox rather than an application \
                     image, so they describe what the runtime costs and not what any particular \
                     application costs to boot. A real service adds its own start-up on top, and \
                     that part is a property of the service."
                        .into(),
                    "health.to_serving includes the runtime's port publication, which a container \
                     started without a published port does not pay. It is timed from the moment \
                     the container is asked for, because that is when an operator starts waiting."
                        .into(),
                    "The build is FROM scratch and runs with --network none, so no registry or \
                     package mirror is involved. That is deliberate: a build starting FROM a real \
                     base image would mostly measure a registry, which network.transfer measures \
                     directly and under a bounded ceiling."
                        .into(),
                    "This is the one module that writes to a host filesystem it cannot put on a \
                     tmpfs. The storage driver is configured daemon-wide and is not this \
                     program's to change - changing it would be T-CONFIG."
                        .into(),
                    "The second build can reuse local layers. Both operations run once. The timing ratio does not establish whether any layer was reused.".into(),
                    "Every figure here measures the container daemon as much as the machine. \
                     The storage driver decides what a layer commit costs, and overlay2 on ext4 \
                     against the same silicon with a copy-on-write-whole-file driver differ by \
                     more than any two CPUs in this market do. The runtime is recorded in \
                     comparability so the comparison layer can refuse on evidence."
                        .into(),
                ],
                comparability: vec![
                    "runtime".into(),
                    "runtime_version".into(),
                    "storage_driver".into(),
                    "context_bytes".into(),
                    "layers".into(),
                    "sandbox".into(),
                ],
                stability_cv_bound: 0.20,
            },
        }
    }
}

impl BenchmarkModule for DeploymentContainer {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    /// Every phase here runs in the daemon or in a container it started, and
    /// none of it is this process's child.
    ///
    /// More completely true of this module than of the database ones. There,
    /// at least the module waits while a container works; here the *build* is
    /// `dockerd` and `buildkitd` doing minutes of compression and layer
    /// commits while this process holds a pipe. The runtime load ceiling would
    /// see all of it as a competing tenant.
    ///
    /// It did not fire during the run that added these phases, and that is not
    /// evidence of anything: the guard needs twenty consecutive seconds over
    /// its threshold, and the phases here are shorter than that on a fast
    /// machine. On a slow one, where the build takes minutes, it would - which
    /// is precisely the machine whose result would then be wrongly degraded.
    fn workload_runs_outside_this_process(&self) -> bool {
        true
    }

    fn estimated_peak_memory_bytes(&self, _params: &ModuleParams) -> u64 {
        crate::container::sandbox_memory_budget_bytes()
    }

    /// Deliberately pessimistic, and by a wide margin.
    ///
    /// Measured on the first host to run this at all: nine seconds, of which
    /// two were the uncached build. Two hundred is more than twenty times that
    /// and is still the right number to publish, because what this feeds is
    /// preflight - the screen where an operator decides whether to let a
    /// benchmark loose on a server that is doing something else. An estimate
    /// that is too low there is a broken promise; one that is too high is a
    /// pleasant surprise.
    ///
    /// And the spread across machines is genuinely enormous. Every figure in
    /// this module is a *daemon* measurement as much as a machine one: the same
    /// build is seconds on an NVMe host with overlay2 and minutes on a small
    /// VPS with a spinning disk and a storage driver that copies whole files on
    /// write. Twelve container starts and an 18 MiB build have a long tail that
    /// a number fitted to a fast machine would hide.
    ///
    /// It replaces a bare `180` with no justification at all, which by this
    /// codebase's own rule was a constant somebody would change casually.
    fn estimated_duration_s(&self, _params: &ModuleParams) -> u64 {
        200
    }

    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        let scratch = params.scratch_dir.as_ref().ok_or_else(|| {
            ModuleError::Precondition(
                "this module needs a scratch directory to generate its build context in, and was \
                 given none."
                    .into(),
            )
        })?;

        let runtime =
            Runtime::for_run(reporter, params.scratch_dir.as_deref()).map_err(not_measured)?;
        let storage = runtime.check_storage(crate::container::space::DEPLOYMENT, Some(scratch))?;
        // Never adopt a context or archive left in a caller's scratch root.
        // A pre-existing Dockerfile or symlink would cross the build boundary.
        let workspace = private_workspace(scratch, runtime.id()).map_err(|error| {
            ModuleError::Precondition(format!("cannot create private build workspace ({error})"))
        })?;
        let context = workspace.join("context");
        let archive = workspace.join("image.tar");
        let tag = format!("darcbench-deploy:{}", runtime.id());
        let mut trace = DeploymentTrace::default();
        let outcome = self.measure(&runtime, &context, &archive, &tag, &storage, &mut trace);

        // The owner label is checked even after a failed build or cancellation.
        runtime.remove_image(&tag);
        let removed = std::fs::remove_dir_all(&workspace);
        let outcome = runtime.finish(outcome);
        let outcome = if let Err(error) = removed {
            let reason = format!(
                "Could not remove the private build workspace ({:?}).",
                error.kind()
            );
            reporter.request_stop(&reason);
            Err(ModuleError::Workload(match outcome {
                Err(first) => format!("{first}. {reason}"),
                Ok(_) => reason,
            }))
        } else {
            outcome
        };
        attach_trace(outcome, trace)
    }
}

impl DeploymentContainer {
    fn measure(
        &self,
        runtime: &Runtime<'_>,
        context: &Path,
        archive: &Path,
        tag: &str,
        storage: &crate::container::space::StorageGuard,
        trace: &mut DeploymentTrace,
    ) -> Result<ModuleOutput, ModuleError> {
        use crate::container::space::NextWrite;

        let context_bytes = write_context(context).map_err(|error| {
            ModuleError::Precondition(format!(
                "could not generate the build context in {}: {error}",
                crate::runtime_exec::elide_home(context)
            ))
        })?;

        let mut metrics = Vec::new();
        let mut warnings = Vec::new();

        // Cold. `--no-cache` rather than a fresh context, because a fresh
        // context would also change what is being built and the two builds
        // would not be the same build.
        storage.recheck(NextWrite::Build)?;
        let first = timed(|| runtime.build(context, tag, true, BUILD_TIMEOUT));
        trace.builds.push(first);
        let uncached = seconds(first);
        let cached = if uncached.is_some() {
            storage.recheck(NextWrite::Build)?;
            let second = timed(|| runtime.build(context, tag, false, BUILD_TIMEOUT));
            trace.builds.push(second);
            seconds(second)
        } else {
            None
        };
        if runtime.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }

        push_build_pair(&mut metrics, &mut warnings, uncached, cached);

        // Archive formats and lengths can differ across engines.
        if uncached.is_some() {
            storage.recheck(NextWrite::Export)?;
            let save = timed(|| runtime.save_image(tag, archive, IMAGE_TIMEOUT));
            trace.save = Some(save);
            if let Some(elapsed) = seconds(save) {
                trace.archive_bytes = std::fs::metadata(archive).ok().map(|m| m.len());
                let bytes = trace.archive_bytes.unwrap_or(0);
                push_rate(&mut metrics, IMAGE_SAVE, "Image write-out", bytes, elapsed);

                // A tag removal permits reimport. The engine may still
                // retain cached layers or content-addressed blobs.
                if bytes > 0 {
                    trace.tag_removed = Some(runtime.remove_image(tag));
                }
                if trace.tag_removed == Some(true) {
                    storage.recheck(NextWrite::Import)?;
                    let load = timed(|| runtime.load_image(archive, IMAGE_TIMEOUT));
                    trace.load = Some(load);
                    if let Some(seconds) = seconds(load) {
                        push_rate(
                            &mut metrics,
                            IMAGE_LOAD,
                            "Local image reimport",
                            bytes,
                            seconds,
                        );
                    }
                }
            }
        }

        if runtime.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        warn_missing_rates(&metrics, &mut warnings);

        // --- startup and health -----------------------------------------------
        //
        // The other half of the deliverable, and for two commits it was
        // declared absent because it needs an image with something runnable in
        // it. It now has one.
        storage.recheck(NextWrite::Startup)?;
        self.measure_startup(runtime, &mut metrics, &mut warnings, storage, trace)?;
        if runtime.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }

        // --- variance -----------------------------------------------------------
        //
        // The manifest declares a stability bound and until this commit nothing
        // in this module checked it. That was harmless while it was unfalsifiable:
        // every metric here was a single observation with `cv: None`, so there was
        // no coefficient of variation to be above anything. The two metrics above
        // are the first with a distribution behind them, which turns a dormant
        // promise into a live one - and an unkept promise in a manifest is worse
        // than an absent one, because the manifest is what a reader trusts.
        //
        // Swept over the metric list rather than checked where the metrics are
        // built, which is the shape `network.transfer` arrived at the hard way:
        // checking inside one construction path made the promise true for the
        // metrics on that path and quietly false for the rest.
        for metric in &metrics {
            let Some(cv) = metric.summary.cv else {
                continue;
            };
            if metric.summary.is_unstable(self.manifest.stability_cv_bound) {
                warnings.push(Warning {
                    code: WarningCode::HighVariance,
                    message: format!(
                        "`{}` varied by {:.0}% across repetitions (bound {:.0}%). Container start \
                         time is a daemon measurement as much as a machine one, so this usually \
                         means the runtime was doing something else - an image being pulled, \
                         another container starting - rather than that the hardware is \
                         inconsistent.",
                        metric.key,
                        cv * 100.0,
                        self.manifest.stability_cv_bound * 100.0
                    ),
                    metric_key: Some(metric.key.clone()),
                });
            }
        }

        let (runtime_version, storage_driver) = runtime.identity();
        let mut context_map = serde_json::Map::new();
        for (key, value) in [
            ("runtime".to_string(), runtime.name()),
            ("runtime_version".to_string(), runtime_version),
            // Declared in `comparability` since this module was written and
            // recorded nowhere until now. It is the fact that decides whether
            // two of these results describe comparable machines.
            ("storage_driver".to_string(), storage_driver),
            ("context_bytes".to_string(), context_bytes.to_string()),
            ("layers".to_string(), LAYERS.to_string()),
            ("files_per_layer".to_string(), FILES_PER_LAYER.to_string()),
            (
                "base_image".to_string(),
                "scratch - nothing is pulled, and the build runs with --network none so it \
                 cannot be. A build FROM a real base image would mostly measure a registry."
                    .to_string(),
            ),
            (
                "startup_base_image".to_string(),
                "busybox, pinned by digest. Chosen for contributing as little of its own as a \
                 running container can: 877 KB and one static binary, so what is measured is the \
                 runtime creating namespaces, mounting an overlay and execing a process. The \
                 build itself still starts FROM scratch."
                    .to_string(),
            ),
            (
                "health_signal".to_string(),
                "First complete HTTP 404 status line from the published loopback port of BusyBox httpd serving an empty tmpfs.".to_owned(),
            ),
            (
                "layer_cache_origin".to_string(),
                "The repeat build enables the local cache immediately after the uncached build. Actual layer reuse is unknown.".to_owned(),
            ),
        ] {
            context_map.insert(key, serde_json::Value::String(value));
        }
        Ok(ModuleOutput {
            metrics,
            warnings,
            context: context_map,
        })
    }
}

impl DeploymentContainer {
    /// Keep guard checks, setup and container teardown outside the HTTP clock.
    fn measure_startup(
        &self,
        runtime: &Runtime<'_>,
        metrics: &mut Vec<Metric>,
        warnings: &mut Vec<Warning>,
        storage: &crate::container::space::StorageGuard,
        trace: &mut DeploymentTrace,
    ) -> Result<(), ModuleError> {
        use crate::container::space::NextWrite;

        trace.launch = LaunchPhase::ImageUnavailable;
        let Some(image) = Image::from_allow_list(BASE_IMAGE_KEY) else {
            warnings.push(not_measured_warning(
                "The startup image is absent from the allow-list.",
            ));
            return Ok(());
        };
        if let Err(error) = runtime.ensure_image_present(image) {
            warnings.push(not_measured_warning(&format!(
                "The local base image is unavailable. Startup and health omitted. {error}"
            )));
            return Ok(());
        }

        trace.launch = LaunchPhase::LimitsUnavailable;
        if let Err(error) = runtime.probe_limits(image) {
            warnings.push(not_measured_warning(&format!(
                "Startup and health omitted because {error}"
            )));
            return Ok(());
        }

        trace.launch = LaunchPhase::Startup;
        let mut starts = Vec::with_capacity(STARTUP_REPS);
        for index in 0..STARTUP_REPS {
            if runtime.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            storage.recheck(NextWrite::Startup)?;
            let started = Instant::now();
            let op = match runtime.run_ephemeral(
                image,
                &format!("{}-start-{index}", runtime.id()),
                &["true"],
                EPHEMERAL_TIMEOUT,
            ) {
                Ok(Some(elapsed)) => operation(elapsed, Outcome::Success),
                Ok(None) => operation(started.elapsed(), Outcome::UnsuccessfulExit),
                Err(_) => operation(started.elapsed(), Outcome::RuntimeError),
            };
            trace.startup.push(op);
            if op.outcome == Outcome::Success {
                starts.push(op.elapsed_ns as f64 / 1e6);
            }
        }
        push_distribution(
            metrics,
            warnings,
            STARTUP,
            "Container start to exit",
            starts,
            STARTUP_REPS,
        );

        // The foreground startup measurement above publishes no port.
        if let Err(error) = runtime.require_loopback() {
            trace.launch = LaunchPhase::LoopbackUnavailable;
            warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                message: error.to_string(),
                metric_key: Some(HEALTH.key.into()),
            });
            return Ok(());
        }
        trace.launch = LaunchPhase::Health;
        let mut serves = Vec::with_capacity(HEALTH_REPS);
        for index in 0..HEALTH_REPS {
            if runtime.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            storage.recheck(NextWrite::Startup)?;
            let response = time_to_serving(runtime, image, index);
            trace.health.push(response);
            if response.outcome == HealthOutcome::Success {
                serves.push(response.elapsed_ns as f64 / 1e6);
            }
        }
        push_distribution(
            metrics,
            warnings,
            HEALTH,
            "Container start to first expected response",
            serves,
            HEALTH_REPS,
        );
        Ok(())
    }
}

/// The clock covers launch, port lookup and polling. Capture the end
/// instant before the sandbox drops. A deadline never enters the timing
/// distribution as if the service had answered at exactly 30 seconds.
fn time_to_serving(runtime: &Runtime<'_>, image: &'static Image, index: usize) -> HealthAttempt {
    let started = Instant::now();
    let failure = |outcome| HealthAttempt {
        elapsed_ns: elapsed_ns(started.elapsed()),
        outcome,
        polls: 0,
        last_status: None,
    };
    let Ok(sandbox) = Sandbox::launch_without_waiting(
        runtime,
        image,
        &format!("{}-health-{index}", runtime.id()),
        &crate::container::Launch {
            command: HEALTH_COMMAND,
            ..Default::default()
        },
    ) else {
        return failure(HealthOutcome::LaunchFailed);
    };
    let Some(address) = sandbox.address() else {
        return failure(HealthOutcome::AddressUnavailable);
    };
    let deadline = started + HEALTH_TIMEOUT;
    let mut polls = 0;
    let mut last_status = None;
    let outcome = loop {
        if runtime.is_cancelled() {
            break HealthOutcome::Cancelled;
        }
        if Instant::now() >= deadline {
            break HealthOutcome::Deadline;
        }
        polls += 1;
        if let Some(status) = http_status(address, deadline) {
            last_status = Some(status);
            if status == 404 {
                let elapsed = started.elapsed();
                if elapsed > HEALTH_TIMEOUT {
                    break HealthOutcome::Deadline;
                }
                return HealthAttempt {
                    elapsed_ns: elapsed_ns(elapsed),
                    outcome: if elapsed.is_zero() {
                        HealthOutcome::ClockUnresolved
                    } else {
                        HealthOutcome::Success
                    },
                    polls,
                    last_status,
                };
            }
        }
        std::thread::sleep(HEALTH_POLL.min(deadline.saturating_duration_since(Instant::now())));
    };
    HealthAttempt {
        elapsed_ns: elapsed_ns(started.elapsed()),
        outcome,
        polls,
        last_status,
    }
}

fn http_status(address: std::net::SocketAddr, phase_end: Instant) -> Option<u16> {
    use std::io::Write;

    let end = phase_end.min(Instant::now() + HTTP_ATTEMPT_TIMEOUT);
    let mut stream =
        crate::web_connection::Connection::connect(address, None, HTTP_ATTEMPT_TIMEOUT, Some(end))
            .ok()?;
    stream.write_all(b"GET / HTTP/1.0\r\n\r\n").ok()?;
    let status = final_status_line(stream)?;
    (Instant::now() <= end).then_some(status)
}

/// Return the numeric code without retaining the peer's text.
fn final_status_line(source: impl std::io::Read) -> Option<u16> {
    use std::io::{BufRead, BufReader};

    let mut line = Vec::new();
    let mut reader = BufReader::new(source.take(512));
    reader.read_until(b'\n', &mut line).ok()?;
    let line = line.strip_suffix(b"\r\n")?;
    let status = line
        .strip_prefix(b"HTTP/1.0 ")
        .or_else(|| line.strip_prefix(b"HTTP/1.1 "))?;
    let [a @ b'2'..=b'5', b @ b'0'..=b'9', c @ b'0'..=b'9', b' ', reason @ ..] = status else {
        return None;
    };
    reason
        .iter()
        .all(|&b| b == b'\t' || (b >= 32 && b != 127))
        .then_some(u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0'))
}
/// How long one HTTP attempt may block.
///
/// Generous next to [`HEALTH_POLL`] because it is a ceiling rather than a
/// cadence: it only matters when the proxy accepts and then holds the
/// connection open without a server behind it, which is exactly the state
/// being waited out.
const HTTP_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(250);

/// Publishes a metric from repeated samples, or says why it did not.
///
/// The only metrics in this module with a real distribution behind them. The
/// threshold for publishing is a majority of the attempted repetitions:
/// below that the machine is failing to start containers, which is a finding
/// about the machine rather than a slow one to be averaged in.
fn push_distribution(
    metrics: &mut Vec<Metric>,
    warnings: &mut Vec<Warning>,
    spec: MetricSpec,
    label: &str,
    samples: Vec<f64>,
    attempted: usize,
) {
    let key = spec.key;
    let needed = attempted.div_ceil(2);
    let Some(summary) = summarize(&samples).filter(|_| samples.len() >= needed) else {
        warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: format!(
                "`{key}` produced {} usable sample(s) from {attempted} attempts, which is not \
                 enough to report. A container that failed to start also finished quickly, so an \
                 average over the ones that worked would describe a machine that was not having \
                 trouble.",
                samples.len()
            ),
            metric_key: Some(key.to_string()),
        });
        return;
    };
    if samples.len() < attempted {
        warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: format!("Only {} of {attempted} attempts for `{key}` succeeded. The distribution includes those successes.", samples.len()),
            metric_key: Some(key.into()),
        });
    }
    metrics.push(Metric {
        key: key.into(),
        label: label.into(),
        unit: spec.unit.into(),
        // The median, not the mean: a start that collided with something else
        // on the daemon is a long tail, and the mean follows it.
        value: summary.median,
        direction: spec.direction,
        outliers: outlier_indices(&samples, 3.5),
        summary,
        // The per-repetition samples are published, not just the summary. For
        // these two metrics the spread *is* part of the finding: a machine
        // whose container starts take 200 ms and occasionally 900 ms is a
        // different machine from one that always takes 350 ms, and a median
        // alone cannot tell them apart.
        samples: samples
            .iter()
            .enumerate()
            .map(|(rep, value)| MetricSample {
                rep: rep as u32,
                value: *value,
                // The value *is* the duration here: both metrics are wall
                // times in milliseconds, so a separate figure would be the
                // same number claiming to be a different one.
                duration_ms: *value,
                warmup: false,
            })
            .collect(),
        measures_dispersion: false,
        tail_quantile: false,
    });
}

fn not_measured_warning(message: &str) -> Warning {
    Warning {
        code: WarningCode::ValidationFailed,
        message: message.to_string(),
        metric_key: Some(STARTUP.key.into()),
    }
}

fn attach_trace(
    outcome: Result<ModuleOutput, ModuleError>,
    trace: DeploymentTrace,
) -> Result<ModuleOutput, ModuleError> {
    // A failed safety check or cleanup can follow a completed operation.
    // Keep the observed prefix even if the module cannot yield any metrics.
    let value = serde_json::json!(trace);
    match outcome {
        Ok(mut output) => {
            output.context.insert("deployment_trace".into(), value);
            Ok(output)
        }
        Err(error) => Err(error.with_evidence("deployment_trace", value)),
    }
}

fn elapsed_ns(duration: Duration) -> u64 {
    duration.as_nanos().try_into().unwrap_or(u64::MAX)
}

fn operation(elapsed: Duration, outcome: Outcome) -> Operation {
    let elapsed_ns = elapsed_ns(elapsed);
    let outcome = if elapsed_ns == 0 && outcome == Outcome::Success {
        Outcome::ClockUnresolved
    } else {
        outcome
    };
    Operation {
        elapsed_ns,
        outcome,
    }
}

fn seconds(op: Operation) -> Option<f64> {
    (op.outcome == Outcome::Success).then_some(op.elapsed_ns as f64 / 1e9)
}

fn timed<F>(work: F) -> Operation
where
    F: FnOnce() -> Result<crate::runtime_exec::Output, ContainerError>,
{
    let started = Instant::now();
    let result = work();
    let elapsed = started.elapsed();
    let outcome = match result {
        Ok(output) if output.succeeded() => Outcome::Success,
        Ok(_) => Outcome::UnsuccessfulExit,
        Err(_) => Outcome::RuntimeError,
    };
    operation(elapsed, outcome)
}
fn push_build_pair(
    metrics: &mut Vec<Metric>,
    warnings: &mut Vec<Warning>,
    uncached: Option<f64>,
    cached: Option<f64>,
) {
    let Some(first) = uncached else {
        warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: "The uncached build failed. The repeat build and its ratio require a successful first build.".into(),
            metric_key: Some(UNCACHED.key.into()),
        });
        return;
    };
    push_seconds(metrics, UNCACHED, "Build without cache", first);
    let Some(second) = cached else {
        warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message:
                "The repeat build failed. The first build is retained and the ratio is unavailable."
                    .into(),
            metric_key: Some(CACHED.key.into()),
        });
        return;
    };
    push_seconds(metrics, CACHED, "Build with cache enabled", second);

    // This is an observed timing ratio. Latency alone cannot tell us
    // whether any individual layer was reused. Omitting slow ratios also
    // changes the denominator of the geometric mean at exactly 1.0.
    let ratio = first / second;
    metrics.push(Metric {
        key: SPEEDUP.key.into(),
        label: "First / repeat build time".into(),
        unit: SPEEDUP.unit.into(),
        value: ratio,
        direction: SPEEDUP.direction,
        summary: single(ratio),
        samples: Vec::new(),
        outliers: Vec::new(),
        measures_dispersion: false,
        tail_quantile: false,
    });
}

fn push_seconds(metrics: &mut Vec<Metric>, spec: MetricSpec, label: &str, seconds: f64) {
    metrics.push(Metric {
        key: spec.key.into(),
        label: label.into(),
        unit: spec.unit.into(),
        value: seconds,
        direction: spec.direction,
        summary: single(seconds),
        samples: Vec::new(),
        outliers: Vec::new(),
        measures_dispersion: false,
        tail_quantile: false,
    });
}

/// Failed save, removal and load operations previously disappeared from
/// the output. Account for each absent phase even when a prerequisite failed.
fn warn_missing_rates(metrics: &[Metric], warnings: &mut Vec<Warning>) {
    for (spec, reason) in [
        (IMAGE_SAVE, "Image export requires a successful build and a nonempty archive with a positive export duration."),
        (IMAGE_LOAD, "Image import requires the exported archive, removal of the local image and a successful timed load."),
    ] {
        if !metrics.iter().any(|m| m.key == spec.key) {
            warnings.push(Warning {
                code: WarningCode::ValidationFailed, metric_key: Some(spec.key.into()),
                message: format!("`{}` was withheld. {reason}", spec.key),
            });
        }
    }
}

fn push_rate(metrics: &mut Vec<Metric>, spec: MetricSpec, label: &str, bytes: u64, seconds: f64) {
    if bytes == 0 || seconds <= 0.0 || !seconds.is_finite() {
        // An archive of no bytes, or an operation that took no measurable
        // time, is not an infinitely fast machine.
        return;
    }
    let mib_per_second = (bytes as f64 / (1024.0 * 1024.0)) / seconds;
    metrics.push(Metric {
        key: spec.key.into(),
        label: label.into(),
        unit: spec.unit.into(),
        value: mib_per_second,
        direction: spec.direction,
        summary: single(mib_per_second),
        samples: Vec::new(),
        outliers: Vec::new(),
        measures_dispersion: false,
        tail_quantile: false,
    });
}

/// A [`Summary`] for a figure with exactly one observation.
///
/// `cv` is `None` rather than zero: zero claims the measurement was perfectly
/// stable, `None` says it was measured once.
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
        // kind - the same reason `cv` is `None` rather than zero.
        mad: None,
        ci95: None,
    }
}

fn not_measured(error: ContainerError) -> ModuleError {
    error.into()
}

#[cfg(test)]
fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("darcbench-deploy-test-{}", unique_suffix()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn readiness_requires_a_bounded_complete_final_status_line() {
        use std::io::Read;
        let one = &b"HTTP/1."[..];
        let two = &b"0 404 Not Found\r\nContent-Length: 0\r\n\r\n"[..];
        assert_eq!(final_status_line(one.chain(two)), Some(404));
        for (code, line) in [
            (404, "HTTP/1.1 404 Not Found\r\n"),
            (200, "HTTP/1.1 200 OK\r\n"),
            (502, "HTTP/1.1 502 Bad Gateway\r\n"),
            (503, "HTTP/1.1 503 Service Unavailable\r\n"),
        ] {
            assert_eq!(final_status_line(line.as_bytes()), Some(code));
        }
        for incomplete in [
            "HTTP/",
            "HTTP/1.0 200",
            "HTTP/1.1 404 Not Found\n",
            "HTTP/1.1 600 bad\r\n",
            "HTTP/1.1 103 Early Hints\r\n",
            "HTTP/1.1 2000 bad\r\n",
            "HTTP/1.1 40x bad\r\n",
            "HTTP/1.0 302 bad\x00line\r\n",
            "HTTP/2.0 200 OK\r\n",
        ] {
            assert_eq!(
                final_status_line(incomplete.as_bytes()),
                None,
                "{incomplete:?}"
            );
        }
        let huge = format!("HTTP/1.1 404 {}\r\n", "x".repeat(512));
        assert_eq!(final_status_line(huge.as_bytes()), None);
    }

    #[test]
    fn the_build_never_adopts_a_leftover_workspace_or_symlink() {
        let scratch = tempdir();
        let owned = private_workspace(&scratch, "run").unwrap();
        std::fs::write(owned.join("marker"), b"original").unwrap();
        assert!(private_workspace(&scratch, "run").is_err());
        std::os::unix::fs::symlink(&owned, scratch.join("deployment-other")).unwrap();
        assert!(private_workspace(&scratch, "other").is_err());
        assert_eq!(std::fs::read(owned.join("marker")).unwrap(), b"original");
        std::fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn the_module_id_is_valid() {
        assert!(ModuleId::new(MODULE_ID).is_ok());
    }

    #[test]
    fn the_dockerfile_pulls_nothing_and_runs_nothing() {
        // The property that makes this module deliverable while the rest of
        // Phase 4 waits on a registry - and the property that makes the number
        // correct, because a build FROM a real base image would mostly measure
        // a registry.
        let dockerfile = dockerfile();
        assert!(!dockerfile.lines().any(|line| line.starts_with("# syntax=")));
        // Directives, not substrings. The comment block explains *why* the
        // build starts FROM scratch rather than FROM a real base image, and a
        // substring count reads that prose as three FROM lines - which is how
        // a test ends up asserting something about English.
        let directives: Vec<&str> = dockerfile
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();

        let from: Vec<&&str> = directives
            .iter()
            .filter(|line| line.starts_with("FROM "))
            .collect();
        assert_eq!(from.len(), 1, "{directives:?}");
        assert_eq!(*from[0], "FROM scratch");

        // No RUN: `scratch` has no shell, and a Dockerfile that needed one
        // would need a base image and would put this module back under the
        // same block as the rest of Phase 4. No ADD either, because ADD can
        // fetch a URL and this build runs with --network none.
        for forbidden in ["RUN ", "ADD ", "FROM scratch AS"] {
            assert!(
                !directives.iter().any(|line| line.starts_with(forbidden)),
                "`{forbidden}` is a directive here: {directives:?}"
            );
        }
        assert_eq!(
            directives
                .iter()
                .filter(|line| line.starts_with("COPY "))
                .count(),
            LAYERS
        );
        // Every directive is one of the two this module emits.
        for line in &directives {
            assert!(
                line.starts_with("FROM ") || line.starts_with("COPY "),
                "unexpected directive: {line}"
            );
        }
    }

    #[test]
    fn the_build_context_is_identical_on_every_machine() {
        // Two machines are only comparable if they built the same thing. A
        // context generated from the clock or from /dev/urandom would make
        // every run's build a different amount of work.
        let first = tempdir();
        let second = tempdir();
        let bytes_a = write_context(&first).unwrap();
        let bytes_b = write_context(&second).unwrap();
        assert_eq!(bytes_a, bytes_b);

        for layer in 0..LAYERS {
            for index in [0usize, FILES_PER_LAYER - 1] {
                let name = format!("layer{layer}/asset{index}.bin");
                assert_eq!(
                    std::fs::read(first.join(&name)).unwrap(),
                    std::fs::read(second.join(&name)).unwrap(),
                    "{name} differs between two generations"
                );
            }
        }
        assert_eq!(
            std::fs::read(first.join("Dockerfile")).unwrap(),
            std::fs::read(second.join("Dockerfile")).unwrap()
        );

        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }

    #[test]
    fn the_context_is_not_trivially_compressible() {
        // A storage driver or an archive format with compression could turn a
        // repeated pattern into nothing and flatter the machine - the same
        // argument web_origin makes about its object bodies. Checked by
        // counting distinct bytes, which a run of zeroes would fail and
        // pseudo-random data passes.
        let dir = tempdir();
        write_context(&dir).unwrap();
        let body = std::fs::read(dir.join("layer0/asset0.bin")).unwrap();
        assert_eq!(body.len(), FILE_BYTES);
        let mut seen = [false; 256];
        for byte in &body {
            seen[*byte as usize] = true;
        }
        let distinct = seen.iter().filter(|s| **s).count();
        assert!(distinct > 200, "only {distinct} distinct byte values");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_context_is_big_enough_to_measure_and_small_enough_not_to_be_a_disk_benchmark() {
        let total = (LAYERS * FILES_PER_LAYER * FILE_BYTES) as u64;
        assert!(total > 8 * 1024 * 1024, "{total} bytes is rounding error");
        // storage.mixed is where the disk is measured, and measuring it again
        // here would put the same device in two categories.
        assert!(
            total < 64 * 1024 * 1024,
            "{total} bytes is a disk benchmark"
        );
    }

    #[test]
    fn failed_operations_keep_their_clock_outside_the_scored_distribution() {
        let failed = timed(|| {
            Err(ContainerError::Start {
                runtime: "/usr/bin/docker".into(),
                detail: "no".into(),
            })
        });
        assert_eq!(failed.outcome, Outcome::RuntimeError);
        assert_eq!(seconds(failed), None);

        let nonzero_exit = timed(|| {
            Ok(crate::runtime_exec::Output {
                stdout: String::new(),
                stderr: "error".into(),
                status: Some(1),
                elapsed: Duration::from_millis(5),
            })
        });
        assert_eq!(nonzero_exit.outcome, Outcome::UnsuccessfulExit);
        assert_eq!(seconds(nonzero_exit), None);
        let zero = operation(Duration::ZERO, Outcome::Success);
        assert_eq!(zero.outcome, Outcome::ClockUnresolved);
        assert_eq!(seconds(zero), None);
    }

    #[test]
    fn a_guard_failure_preserves_a_successful_first_build_without_metrics() {
        let trace = DeploymentTrace {
            builds: vec![operation(Duration::from_nanos(123456789), Outcome::Success)],
            ..Default::default()
        };
        let result = attach_trace(Err(ModuleError::Precondition("space".into())), trace);
        let (cause, context) = result.err().unwrap().into_parts();
        assert!(matches!(cause, ModuleError::Precondition(_)));
        let data = &context["deployment_trace"];
        assert_eq!(
            data["builds"],
            serde_json::json!([{"elapsed_ns":123456789, "outcome":"success"}])
        );
        assert_eq!(data["launch"], "not_reached");
        assert!(data["save"].is_null());
    }

    #[test]
    fn missing_transfer_phases_and_partial_startups_are_explicit() {
        let mut metrics = vec![];
        let mut warnings = vec![];
        warn_missing_rates(&metrics, &mut warnings);
        assert_eq!(warnings.len(), 2);
        assert!(warnings.iter().all(|w| w.code.degrades_result()));
        warnings.clear();
        push_rate(&mut metrics, IMAGE_SAVE, "save", 1 << 20, 1.0);
        warn_missing_rates(&metrics, &mut warnings);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].metric_key.as_deref(), Some("image.load"));
        warnings.clear();
        push_rate(&mut metrics, IMAGE_LOAD, "load", 1 << 20, 1.0);
        warn_missing_rates(&metrics, &mut warnings);
        assert!(warnings.is_empty());
        push_distribution(
            &mut metrics,
            &mut warnings,
            STARTUP,
            "start",
            vec![5.0; STARTUP_REPS - 1],
            STARTUP_REPS,
        );
        assert_eq!(metrics.last().unwrap().summary.n, STARTUP_REPS - 1);
        assert_eq!(warnings[0].metric_key.as_deref(), Some("startup.cold"));
    }

    #[test]
    fn a_rate_is_not_reported_for_no_bytes_or_no_time() {
        // Either would be an infinitely fast machine.
        let mut metrics = Vec::new();
        push_rate(&mut metrics, IMAGE_SAVE, "x", 0, 1.0);
        push_rate(&mut metrics, IMAGE_SAVE, "x", 1024, 0.0);
        push_rate(&mut metrics, IMAGE_SAVE, "x", 1024, -1.0);
        assert!(metrics.is_empty());

        push_rate(&mut metrics, IMAGE_SAVE, "x", 1024 * 1024, 1.0);
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].value, 1.0);
    }

    #[test]
    fn the_manifest_declares_the_two_things_this_module_does_not_do() {
        // Startup and health are in the deliverable and are not measured. A
        // reader must find that stated rather than infer it from an absence.
        let manifest = DeploymentContainer::new().manifest().clone();
        // Startup and health were declared absent for two commits and are now
        // delivered. What has to stay declared is the narrower thing that is
        // still true: they measure the runtime, not an application.
        assert!(manifest
            .limitations
            .iter()
            .any(|note| note.contains("rather than an application image")));
        // The timing pair cannot establish that a layer was reused.
        assert!(manifest
            .limitations
            .iter()
            .any(|note| note.contains("does not establish whether any layer was reused")));
    }

    #[test]
    fn the_manifest_admits_it_writes_to_a_host_filesystem() {
        // Every other Phase 4 module puts its data on a tmpfs. This one cannot
        // - the storage driver is daemon-wide and changing it would be
        // T-CONFIG - so the bound is declared instead.
        let manifest = DeploymentContainer::new().manifest().clone();
        assert!(manifest.max_bytes_written > 0);
        assert_eq!(manifest.max_network_bytes, 0);
        let params = ModuleParams::for_profile(darcbench_protocol::Profile::Standard);
        assert_eq!(
            DeploymentContainer::new().estimated_peak_memory_bytes(&params),
            1024 * 1024 * 1024
        );
        assert!(manifest
            .limitations
            .iter()
            .any(|note| note.contains("host filesystem")));
        assert!(manifest.cleanup.contains("label"));
    }

    #[test]
    fn an_observed_slowdown_is_a_ratio_below_one() {
        for warm in [1.49, 1.50, 1.51, 3.0] {
            let mut metrics = Vec::new();
            let mut warnings = Vec::new();
            push_build_pair(&mut metrics, &mut warnings, Some(1.5), Some(warm));
            let ratio = metrics
                .iter()
                .find(|m| m.key == SPEEDUP.key)
                .expect("both builds succeeded");
            assert_eq!(ratio.value, 1.5 / warm);
            assert_eq!(metrics.len(), 3);
            assert!(warnings.iter().all(|w| !w.message.contains("did not hit")));
        }
    }

    #[test]
    fn an_unsuccessful_second_build_keeps_the_first() {
        let mut metrics = Vec::new();
        let mut warnings = Vec::new();
        push_build_pair(&mut metrics, &mut warnings, Some(1.5), None);
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].key, UNCACHED.key);
        assert_eq!(metrics[0].value, 1.5);
        assert!(warnings
            .iter()
            .any(|w| w.metric_key.as_deref() == Some(CACHED.key)));
        assert!(!warnings
            .iter()
            .any(|w| w.metric_key.as_deref() == Some(UNCACHED.key)));
    }
}
