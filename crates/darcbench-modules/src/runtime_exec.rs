//! Finding and safely executing an interpreter the operator installed.
//!
//! Shared by every Phase 3 runtime module, because the dangerous part is the
//! same for all of them and must not be re-decided per module.
//!
//! # The threat this exists for
//!
//! `docs/THREAT-MODEL.md` T-EXEC. The adversary is **a2, a local unprivileged
//! user on the host** - not the operator, who controls the machine anyway.
//! Shared and reseller hosting is the common case in this market and the agent
//! is frequently run as root, so if a compromised account can write
//! `/usr/local/bin/php`, a benchmark that executes "the PHP it found" hands that
//! account root.
//!
//! Three things together make that not happen, and none of them is sufficient
//! alone:
//!
//! 1. **A compile-time allow-list of absolute paths.** `$PATH` is never
//!    consulted. It is environment, and a benchmark that runs whatever `php`
//!    resolves to runs whatever the environment says.
//! 2. **A safe-path check.** The binary *and every ancestor directory* must be
//!    owned by uid 0 and must not be group- or world-writable. Checking only
//!    the file is the classic mistake: `/usr/local/bin` being writable is just
//!    as good as `/usr/local/bin/php` being writable, because the attacker can
//!    replace the file.
//! 3. **Fixed argv, no shell, and a cleared environment.** Not a filtered one -
//!    PHP reads `PHP_INI_SCAN_DIR`, Node reads `NODE_OPTIONS`, and a filter is
//!    a list of the variables somebody thought of.
//!
//! See [ADR-0013](../../../docs/adr/0013-executing-a-discovered-runtime.md).

use crate::harness::{time_reps, RepOutcome};
use crate::module::{InterpreterEvent, ModuleError, ModuleParams, ModuleReporter};
use darcbench_protocol::metrics::{Direction, Metric, Warning, WarningCode};
use darcbench_protocol::stats::{metric_outlier_indices, summarize};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

mod resident;
pub(crate) use resident::Watch as ResidentWatch;

/// Why a candidate interpreter was not used.
///
/// Reported rather than swallowed: "no PHP found" and "PHP found at a path a
/// non-root user can write" are very different facts, and the operator can act
/// on the second.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub path: PathBuf,
    pub reason: String,
}

/// An interpreter that passed every check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interpreter {
    pub path: PathBuf,
}

impl Interpreter {
    /// Resolve aliases for execution, but never publish a private symlink
    /// target (e.g. a local installation under a home directory).
    pub(crate) fn reported_path(&self) -> &str {
        if self.path.starts_with("/usr")
            || self.path.starts_with("/opt")
            || self.path.starts_with("/bin")
        {
            self.path.to_str().unwrap_or("[redacted]")
        } else {
            "[redacted]"
        }
    }
}

/// Picks the first allow-listed path that exists and is safe to execute.
///
/// Returns the rejections alongside, so a module can disclose *why* it declined
/// a runtime that is visibly installed.
pub fn discover(candidates: &[&str]) -> (Option<Interpreter>, Vec<Rejection>) {
    let mut rejections = Vec::new();
    let mut chosen = None;
    for candidate in candidates {
        let path = Path::new(candidate);
        if !path.exists() {
            // Absence is the normal case for most of an allow-list and is not
            // worth reporting: a machine with PHP 8.3 is not misconfigured for
            // lacking PHP 7.4.
            continue;
        }
        match check_safe(path) {
            // Every candidate is checked even after one has been chosen,
            // because the rejection list is a security advisory in its own
            // right and returning early hid the most important entries. The
            // first safe path wins, but a *later* unsafe one still gets
            // reported - and on a default `$PATH`, `/usr/local/bin` precedes
            // `/usr/bin`, so the writable binary that used to go unreported was
            // exactly the one the operator's own shell would execute.
            Ok(resolved) => {
                if chosen.is_none() {
                    chosen = Some(Interpreter { path: resolved });
                }
            }
            Err(reason) => rejections.push(Rejection {
                path: path.to_path_buf(),
                reason,
            }),
        }
    }
    (chosen, rejections)
}

/// The safe-path check: is this file, and everything above it, root-owned and
/// unwritable by anyone else?
///
/// Symlinks are resolved first, because the check has to apply to what will
/// actually be executed rather than to the name used to reach it. `/usr/bin/php`
/// pointing at a world-writable file elsewhere must fail, and it does.
///
/// Then [`check_unresolved_chain`] applies the check a second time to the path
/// as written, because resolving first answers "is the target safe?" and leaves
/// "could somebody else have chosen that target?" unasked.
fn check_safe(path: &Path) -> Result<PathBuf, String> {
    let entry =
        std::fs::symlink_metadata(path).map_err(|error| format!("cannot be inspected: {error}"))?;
    if entry.is_symlink() && entry.uid() != 0 {
        return Err("interpreter symlink is not owned by root".into());
    }
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("cannot be resolved: {error}"))?;

    let metadata =
        std::fs::metadata(&resolved).map_err(|error| format!("cannot be inspected: {error}"))?;
    if !metadata.is_file() {
        return Err("is not a regular file".into());
    }
    if metadata.mode() & 0o111 == 0 {
        return Err("is not executable".into());
    }
    if let Some(problem) = unsafe_ownership(&metadata) {
        return Err(format!("{problem}, so a non-root user could replace it"));
    }

    // Every ancestor, up to and including `/`. A writable directory anywhere on
    // the path is as good as a writable file: whoever can write the directory
    // can replace what is in it.
    let mut ancestor = resolved.parent();
    while let Some(directory) = ancestor {
        let metadata = std::fs::metadata(directory)
            .map_err(|error| format!("an ancestor cannot be inspected: {error}"))?;
        if let Some(problem) = unsafe_ownership(&metadata) {
            return Err(format!(
                "a parent directory {problem}, so a non-root user could replace the binary"
            ));
        }
        ancestor = directory.parent();
    }

    check_unresolved_chain(path)?;
    Ok(resolved)
}

/// The same check applied to the path *as written*, without following links.
///
/// The walk above covers the resolved path only, which leaves a gap: an
/// attacker who controls a directory symlink on the way to an allow-listed
/// *name* chooses which root-owned binary the resolved path lands on. If
/// `/usr/local/bin` were an attacker-owned symlink, `/usr/local/bin/node` would
/// canonicalise into a directory they picked, and every check above would then
/// be applied to a target they chose rather than to the one the allow-list
/// meant.
///
/// It is not a privilege escalation - the target must still pass every check,
/// so the substitution can only be another root-owned, root-writable-only
/// binary - but "you may choose which trusted binary we execute" is not a
/// property worth leaving in a program whose whole argument is that it does not
/// execute what it has not verified.
///
/// `symlink_metadata`, not `metadata`: this walk exists precisely to see the
/// links rather than what they point at.
fn check_unresolved_chain(path: &Path) -> Result<(), String> {
    for component in path.ancestors().skip(1) {
        if component.as_os_str().is_empty() {
            continue;
        }
        let metadata = std::fs::symlink_metadata(component)
            .map_err(|error| format!("`{}` cannot be inspected: {error}", component.display()))?;

        if metadata.file_type().is_symlink() {
            // Permission bits on a symlink are meaningless on Linux - they are
            // conventionally 0777 and the kernel ignores them - so ownership is
            // the whole check. Whoever owns the link chooses where it points.
            if metadata.uid() != 0 {
                return Err(format!(
                    "`{}` is a symlink owned by uid {}, not root, so a non-root user could \
                     retarget it and choose which binary this name resolves to",
                    component.display(),
                    metadata.uid()
                ));
            }
            continue;
        }
        if let Some(problem) = unsafe_ownership(&metadata) {
            return Err(format!(
                "`{}` {problem}, so a non-root user could redirect this path",
                component.display()
            ));
        }
    }
    Ok(())
}

/// `None` when a directory cannot be written by anyone but its owner.
///
/// A weaker check than [`unsafe_ownership`] on purpose: this is applied to the
/// agent's *own* scratch directory, which is owned by whatever user the agent
/// runs as rather than necessarily by root. What matters there is that nobody
/// *else* can write it, because whoever can write the directory chooses what
/// the interpreter executes.
///
/// The sticky bit is not an escape. `/tmp` is `1777` and a sticky directory
/// stops one user deleting another's files - it does nothing to stop a file
/// being created at a name nobody has claimed yet, which is the whole attack.
pub fn directory_is_writable_by_others(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    let mode = metadata.mode();
    if mode & 0o020 != 0 {
        return Some(format!("is group-writable (mode {:o})", mode & 0o7777));
    }
    if mode & 0o002 != 0 {
        return Some(format!("is world-writable (mode {:o})", mode & 0o7777));
    }
    None
}

/// A path rendered for a message a human will read, with any home directory
/// elided to `~`.
///
/// `docs/PRIVACY.md` says usernames and paths inside home directories are
/// **never** collected, and the scratch directory defaults to
/// `$XDG_STATE_HOME/darcbench` - which is under `$HOME` for any agent not run
/// as root. A precondition failure naming it therefore wrote a username into
/// the bundle, which is signed, and would then be published.
///
/// Found by scanning the first field corpus before publishing it: one bundle
/// carried `/home/ubuntu/.local/state/darcbench/scratch` in a `node.runtime`
/// error. Generic and harmless in that instance, and a breach of a guarantee
/// the project states and tests for, which is the part that matters.
///
/// A string transform rather than a lookup of `$HOME`: this crate reads nothing
/// about the host it is not measuring, and the shape is what identifies a home
/// directory here regardless of whose it is. The operator still gets an
/// actionable path, because `~/.local/state/darcbench/scratch` is unambiguous
/// on the machine that produced it.
pub fn elide_home(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(rest) = text.strip_prefix("/root") {
        if rest.is_empty() || rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    let Some(rest) = text.strip_prefix("/home/") else {
        return text;
    };
    // `/home/alice/x` -> `~/x`; `/home/alice` -> `~`; `/home` alone is not a
    // home directory and is left as it is by the `strip_prefix` above failing.
    match rest.find('/') {
        Some(cut) => format!("~{}", &rest[cut..]),
        None if rest.is_empty() => text,
        None => "~".to_string(),
    }
}

/// `None` when this inode is root-owned and writable only by root.
fn unsafe_ownership(metadata: &std::fs::Metadata) -> Option<String> {
    if metadata.uid() != 0 {
        return Some(format!("is owned by uid {}, not root", metadata.uid()));
    }
    let mode = metadata.mode();
    if mode & 0o020 != 0 {
        return Some(format!("is group-writable (mode {:o})", mode & 0o7777));
    }
    if mode & 0o002 != 0 {
        return Some(format!("is world-writable (mode {:o})", mode & 0o7777));
    }
    // Irrelevant while the agent is root, which is the common case - but the
    // agent is not *required* to be root, and an unprivileged agent executing a
    // root-owned setuid binary spawns a root child pointed at a script in a
    // directory that agent owns. That is the same attack with the privilege
    // direction reversed, and it costs one comparison to refuse.
    if mode & 0o4000 != 0 {
        return Some("is setuid".to_string());
    }
    if mode & 0o2000 != 0 {
        return Some("is setgid".to_string());
    }
    None
}

/// A fresh, private directory per module invocation. Node writes its module
/// tree beside the script, so a guard over just the script cannot clean up a
/// cancelled child. Never reuse a tree left behind by an aborted process.
#[derive(Debug)]
pub struct ScriptFile {
    pub path: PathBuf,
    directory: PathBuf,
}

impl ScriptFile {
    pub fn write(scratch: &Path, name: &str, content: &str) -> Result<Self, ModuleError> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        use std::path::Component;
        if !scratch.is_absolute()
            || scratch.components().any(|c| c == Component::ParentDir)
            || Path::new(name).file_name() != Some(name.as_ref())
        {
            return Err(ModuleError::Precondition(
                "invalid runtime scratch path".into(),
            ));
        }

        // Inspect ancestors before creating anything. A private leaf under
        // another user's writable parent could be replaced before exec.
        let invalid = || {
            ModuleError::Precondition(
                "runtime scratch directory or ancestor is inaccessible, linked, owned by another \
             user or writable by others. Use a private state directory. See T-EXEC."
                    .into(),
            )
        };
        for path in scratch.ancestors().collect::<Vec<_>>().into_iter().rev() {
            let metadata = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::DirBuilder::new()
                        .mode(0o700)
                        .create(path)
                        .map_err(|_| invalid())?;
                    std::fs::symlink_metadata(path).map_err(|_| invalid())?
                }
                Err(_) => return Err(invalid()),
            };
            let ours = metadata.uid() == rustix::process::geteuid().as_raw();
            let trusted_parent = path != scratch && metadata.uid() == 0;
            let sticky_parent = trusted_parent && metadata.mode() & 0o1000 != 0;
            if !metadata.is_dir()
                || (!ours && !trusted_parent)
                || (metadata.mode() & 0o022 != 0 && !sticky_parent)
            {
                return Err(invalid());
            }
        }

        let nonce = darcbench_protocol::RunId::try_new().map_err(|_| invalid())?;
        let directory = scratch.join(format!("darcbench-runtime-{nonce}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|_| invalid())?;
        // Arm cleanup before any operation that can fail, including write_all.
        let script = Self {
            path: directory.join(name),
            directory,
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&script.path)
            .map_err(|error| {
                ModuleError::Precondition(format!("cannot create the workload script: {error}"))
            })?;
        std::io::Write::write_all(&mut file, content.as_bytes()).map_err(|error| {
            ModuleError::Precondition(format!("cannot write the workload script: {error}"))
        })?;
        Ok(script)
    }
}

impl Drop for ScriptFile {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.directory) {
            if error.kind() != std::io::ErrorKind::NotFound {
                use std::io::Write;
                // Cleanup must survive a closed diagnostic pipe.
                let _ = writeln!(
                    std::io::stderr(),
                    "darcbench: could not remove the private runtime scratch tree: {error}"
                );
            }
        }
    }
}

const COLD_STARTS: u32 = 8;

/// Planning assumption, not a timeout. Charge each interpreter launch,
/// including all eight in every cold-start batch. Allow five search probes
/// per workload plus the producer's confirmation allowance. Slow hosts,
/// longer searches and scheduling pauses can exceed the estimate.
pub(crate) fn estimated_seconds(
    params: &ModuleParams,
    workloads: usize,
    confirmations: u64,
) -> u64 {
    const LAUNCH_MS: u64 = 250;
    let repetitions = u64::from(params.warmup_reps) + u64::from(params.measured_reps);
    let work = params.target_rep_ms.saturating_add(LAUNCH_MS);
    let measured = work
        .saturating_mul(workloads as u64)
        .saturating_add(u64::from(COLD_STARTS) * LAUNCH_MS);
    let probes = (5 + confirmations) * workloads as u64;
    let calibration = probes.saturating_mul(params.target_rep_ms / 2 + LAUNCH_MS);
    measured
        .saturating_mul(repetitions)
        .saturating_add(calibration)
        .saturating_add(LAUNCH_MS) // description
        .div_ceil(1000)
}

/// Shared wire contract for the two embedded workload scripts. Child output
/// is untrusted. Keep paths, diagnostics and parser errors out of evidence.
pub(crate) struct Invocation<'a> {
    interpreter: &'a Interpreter,
    script: &'a ScriptFile,
    timeout: Duration,
    reporter: &'a dyn ModuleReporter,
    timed_out: AtomicBool,
    resident: ResidentWatch,
    startup_waits: AtomicU8,
}

// The fixed-repetition harness checks the reporter between attempts. A
// timeout or excess RSS must stop the module there, even on a warmup.
impl ModuleReporter for Invocation<'_> {
    fn is_cancelled(&self) -> bool {
        self.timed_out.load(Ordering::Relaxed)
            || self.resident.exceeded()
            || self.reporter.is_cancelled()
    }

    fn sample(
        &self,
        key: &str,
        unit: &str,
        rep: u32,
        warmup: bool,
        value: f64,
        duration_ms: f64,
        progress: f64,
    ) {
        self.reporter
            .sample(key, unit, rep, warmup, value, duration_ms, progress);
    }

    fn warn(&self, warning: Warning) {
        self.reporter.warn(warning);
    }
}

impl<'a> Invocation<'a> {
    pub(crate) fn new(
        interpreter: &'a Interpreter,
        script: &'a ScriptFile,
        timeout: Duration,
        reporter: &'a dyn ModuleReporter,
        resident_bytes: u64,
    ) -> Self {
        Self {
            interpreter,
            script,
            timeout,
            reporter,
            timed_out: AtomicBool::new(false),
            resident: ResidentWatch::new(resident_bytes),
            startup_waits: AtomicU8::new(0),
        }
    }

    /// Combine the supervisors used across all cold starts, including warmups.
    pub(crate) fn startup_wait_method(&self) -> &'static str {
        match self.startup_waits.load(Ordering::Relaxed) {
            0 => "unobserved",
            PIDFD_POLL => "pidfd_poll",
            WAITID_FALLBACK => "waitid_250us",
            _ => "mixed",
        }
    }

    pub(crate) fn record_supervision(
        &self,
        context: &mut serde_json::Map<String, serde_json::Value>,
        warnings: &mut Vec<Warning>,
    ) {
        let method = self.startup_wait_method();
        context.insert("startup_wait_method".into(), method.into());
        context.insert("resident_watch".into(), self.resident.summary());
        if method == "mixed" {
            let warning = Warning {
                code: WarningCode::ValidationFailed,
                message: "The process exit wait method changed within this run. Cold start measurements include different supervision delays.".into(),
                metric_key: Some("startup.cold".into()),
            };
            self.reporter.warn(warning.clone());
            warnings.push(warning);
        }
    }

    pub(crate) fn repetitions(
        &self,
        params: &ModuleParams,
        key: &str,
        unit: &str,
        completed_units: f64,
        total_units: f64,
        mut run_rep: impl FnMut(u32) -> (f64, f64),
    ) -> Result<RepOutcome, ModuleError> {
        let outcome = time_reps(
            params,
            self,
            key,
            unit,
            completed_units,
            total_units,
            |rep| {
                let started = Instant::now();
                let (value, duration_ms) = run_rep(rep);
                // A failed script has no internal timer. Retain the elapsed
                // attempt in the raw evidence alongside the zero sentinel.
                if value == 0.0 {
                    (0.0, started.elapsed().as_secs_f64() * 1000.0)
                } else {
                    (value, duration_ms)
                }
            },
        );
        // Also handle an abort during the last invocation of the last batch,
        // when the harness will make no further cancellation check.
        if self.reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        if self.timed_out.load(Ordering::Relaxed) {
            return Err(ModuleError::Workload(format!(
                "runtime timed out during `{key}`"
            )));
        }
        if self.resident.exceeded() {
            return Err(ModuleError::Workload(format!(
                "runtime exceeded the {} MiB resident memory threshold during `{key}`",
                self.resident.limit_bytes >> 20,
            )));
        }
        outcome
    }

    fn invoke(
        &self,
        action: &str,
        iterations: Option<u64>,
    ) -> Result<serde_json::Value, ModuleError> {
        let script = self.script.path.to_str().ok_or_else(|| {
            ModuleError::Precondition("runtime scratch path is not valid UTF-8".into())
        })?;
        let count = iterations.map(|n| n.to_string());
        let mut args = vec![script, action];
        if let Some(count) = count.as_deref() {
            args.push(count);
        }
        let failure = |reason: &str| {
            let message = format!("runtime {action} {reason}");
            if action == "describe" {
                ModuleError::Precondition(message)
            } else {
                ModuleError::Workload(message)
            }
        };
        let output = run_cancellable(
            self.interpreter,
            &args,
            self.timeout,
            self.reporter,
            &self.resident,
            (action == "noop").then_some(&self.startup_waits),
        )
        .map_err(|error| match error {
            ExecError::Cancelled => ModuleError::Cancelled,
            ExecError::ResidentLimit { limit_bytes } => failure(&format!(
                "exceeded the {} MiB resident memory threshold",
                limit_bytes >> 20,
            )),
            ExecError::Timeout { .. } => {
                self.timed_out.store(true, Ordering::Relaxed);
                failure("timed out")
            }
            ExecError::Spawn { .. } => failure("could not start"),
            ExecError::Read { .. } => failure("could not be read"),
        })?;
        if !output.succeeded() {
            return Err(failure(&format!(
                "exited unsuccessfully (status {:?})",
                output.status
            )));
        }
        // PHP can prefix the JSON line with an ini or startup notice. Only
        // accept the final nonempty line, never an earlier unrelated object.
        let result = output
            .stdout
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .ok_or_else(|| failure("produced no usable JSON"))?;
        let kind = if iterations.is_some() {
            "measure"
        } else {
            action
        };
        if result["kind"] != kind {
            return Err(failure("returned an unexpected response"));
        }
        if let Some(n) = iterations {
            let elapsed = result["elapsed_ms"].as_f64().unwrap_or_default();
            if result["workload"] != action
                || result["ops"] != n
                || elapsed <= 0.0
                || !(n as f64 / (elapsed / 1000.0)).is_finite()
            {
                return Err(failure("returned inconsistent measurement data"));
            }
        }
        Ok(result)
    }

    pub(crate) fn describe(
        &self,
        strings: &[&str],
        flags: &[&str],
    ) -> Result<serde_json::Value, ModuleError> {
        let data = self.invoke("describe", None)?;
        if !strings
            .iter()
            .all(|key| data[*key].as_str().is_some_and(|s| !s.is_empty()))
            || !flags.iter().all(|key| data[*key].is_boolean())
        {
            return Err(ModuleError::Precondition(
                "runtime description lacks required facts".into(),
            ));
        }
        // The scripts only disclose scalar metadata and a list of extension
        // names. Reject paths, control characters and nested output instead
        // of copying arbitrary JSON into a signed bundle.
        let safe = |value: &serde_json::Value| match value {
            serde_json::Value::String(s) => {
                s.len() <= 256 && !s.contains(['/', '\\']) && !s.contains(char::is_control)
            }
            serde_json::Value::Bool(_) | serde_json::Value::Number(_) | serde_json::Value::Null => {
                true
            }
            _ => false,
        };
        if !data.as_object().is_some_and(|fields| {
            fields.values().all(|value| {
                safe(value)
                    || value
                        .as_array()
                        .is_some_and(|items| items.len() <= 64 && items.iter().all(safe))
            })
        }) {
            return Err(ModuleError::Precondition(
                "runtime description contains unexpected data".into(),
            ));
        }
        Ok(data)
    }

    pub(crate) fn measure<T: serde::de::DeserializeOwned>(
        &self,
        workload: &str,
        iterations: u64,
    ) -> Result<T, ModuleError> {
        serde_json::from_value(self.invoke(workload, Some(iterations))?)
            .map_err(|_| ModuleError::Workload(format!("invalid result for {workload}")))
    }

    /// An incomplete batch is a failed sample, never a slower cold start.
    pub(crate) fn cold_start(&self) -> (f64, f64) {
        let started = Instant::now();
        let complete = (0..COLD_STARTS).all(|_| self.invoke("noop", None).is_ok());
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        (
            if complete {
                elapsed / f64::from(COLD_STARTS)
            } else {
                0.0
            },
            elapsed,
        )
    }
}

/// Shared evidence and summary rules for the two script runtimes.
pub(crate) fn push_metric(
    metrics: &mut Vec<Metric>,
    warnings: &mut Vec<Warning>,
    key: &str,
    label: &str,
    unit: &str,
    direction: Direction,
    outcome: RepOutcome,
) {
    warnings.extend(outcome.warnings);
    let samples = outcome.measured;
    let raw = outcome.samples;
    let usable: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if usable.len() >= 3 && usable.len() < samples.len() {
        warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: format!(
                "{} failed repetitions of `{key}` are recorded as zero and excluded from the summary.",
                samples.len() - usable.len()
            ),
            metric_key: Some(key.into()),
        });
    }
    match summarize(&usable) {
        Some(summary) if usable.len() >= 3 => metrics.push(Metric {
            key: key.into(),
            label: label.into(),
            value: summary.median,
            unit: unit.into(),
            direction,
            outliers: metric_outlier_indices(&raw, 3.5),
            summary,
            samples: raw,
            measures_dispersion: false,
            tail_quantile: false,
        }),
        _ => warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: format!(
                "`{key}` produced {} usable repetitions, below the three needed to report a \
                 value. The metric is withheld.",
                usable.len()
            ),
            metric_key: Some(key.to_string()),
        }),
    }
}

/// What a child produced.
#[derive(Clone, Debug)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub status: Option<i32>,
    pub elapsed: Duration,
}

impl Output {
    pub fn succeeded(&self) -> bool {
        self.status == Some(0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("runtime invocation cancelled")]
    Cancelled,
    #[error("could not start `{path}`: {source}")]
    Spawn {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("`{path}` did not finish within {seconds}s and was killed")]
    Timeout { path: String, seconds: u64 },
    #[error("runtime exceeded its resident memory threshold of {limit_bytes} bytes")]
    ResidentLimit { limit_bytes: u64 },
    #[error("could not complete child I/O for `{path}`: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Longest to keep waiting for a child's output after the child itself has
/// gone, or has been killed.
///
/// Needed because "the child exited" and "the pipes reached EOF" are different
/// events: a pipe reaches EOF when *every* write end closes, including one a
/// grandchild inherited. Without this bound a double-forking child holds the
/// agent for as long as its orphan lives - measured at ten seconds under a
/// two-second timeout before the bound existed.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Longest to wait for a killed child to actually die.
///
/// `SIGKILL` cannot be caught, but it cannot interrupt uninterruptible sleep
/// either, so a child stuck in D-state does not die until it leaves it. An
/// unbounded `wait()` there would block the agent indefinitely - which is
/// precisely the hang the timeout exists to prevent.
const REAP_GRACE: Duration = Duration::from_secs(2);

/// Most output retained from each child stream.
///
/// The reader must continue consuming after this boundary: stopping at the
/// limit would fill the pipe and deadlock the child, recreating the failure the
/// reader threads exist to prevent. Bytes beyond the boundary are discarded
/// while their count is retained, and [`CapturedOutput::render`] appends an
/// explicit marker to the preserved prefix.
const MAX_CAPTURED_OUTPUT_BYTES: usize = 1024 * 1024;

/// Runs an interpreter with a fixed argument vector and a cleared environment.
///
/// # What this function will not do
///
/// It takes `&[&str]` rather than anything stringly-typed from a caller, it
/// never invokes a shell, and it never consults `$PATH` - `Command::new` is
/// given an already-resolved absolute path. Nothing here can be made to run a
/// different program by any input the agent accepts.
///
/// `stdin` is null so a child that decides to read from it exits rather than
/// blocking forever against a terminal the agent may not have.
///
/// # Why the output is drained on threads
///
/// The obvious shape - poll `try_wait` in a loop, then `wait_with_output` - is
/// wrong in a way that only shows up under load, and an audit reproduced it:
/// with both streams piped and nobody reading, a child that writes past the
/// 64 KiB pipe buffer blocks in `write()`, never exits, and is reported as a
/// timeout. Stderr alone is enough, because the two buffers are independent.
/// For a PHP whose `display_errors` is on and which emits one notice per call,
/// that is not a corner case.
///
/// So each stream gets a reader thread from the moment the child starts, and
/// every wait in here is bounded. A reader that is still blocked because a
/// grandchild holds the pipe open is abandoned rather than joined: its output
/// is lost, which is the right trade against holding the agent hostage.
pub fn run(
    interpreter: &Interpreter,
    args: &[&str],
    timeout: Duration,
) -> Result<Output, ExecError> {
    run_with_stdin(interpreter, args, None, timeout)
}

/// [`run`], with bytes written to the child's standard input.
///
/// # Why this exists, and why it is safer than the obvious alternative
///
/// `wordpress.*` has to get a 1.6 MB fixture into a container. There are three
/// ways to do that and two of them are worse.
///
/// A **bind mount** is forbidden outright: `no_host_path_can_reach_the_
/// argument_vector` is the isolation, and it is not negotiable for a
/// convenience.
///
/// A **`docker cp`** would put a host path into an argument vector - the thing
/// `Runtime::build` is already a grudging exception to - and the exception
/// would be much weaker here, because a build context is copied *into an image*
/// while `cp` writes into a running container's filesystem.
///
/// A **pipe** puts nothing in the vector at all. The data never has a name the
/// runtime can see, no path is constructed, and the container reads it the way
/// it would read any stream. It is strictly the smallest of the three.
///
/// The write happens on its own thread for the same reason the reads do: a
/// child that has not started reading yet, or that never will, must not be able
/// to block this process in `write()` past the timeout. The pipe is closed when
/// the write finishes, so a child waiting on EOF gets one.
pub fn run_with_stdin(
    interpreter: &Interpreter,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<Output, ExecError> {
    execute(interpreter, args, input, timeout, None, None, None)
}

#[derive(Clone, Copy)]
struct Checks<'a> {
    resident: &'a ResidentWatch,
    startup_waits: Option<&'a AtomicU8>,
}

/// A cancellable child gets a private process group. Non-workload callers
/// such as proxy validators retain their original process semantics.
pub(crate) fn run_cancellable(
    interpreter: &Interpreter,
    args: &[&str],
    timeout: Duration,
    reporter: &dyn ModuleReporter,
    resident: &ResidentWatch,
    startup_waits: Option<&AtomicU8>,
) -> Result<Output, ExecError> {
    if resident.exceeded() {
        return Err(ExecError::ResidentLimit {
            limit_bytes: resident.limit_bytes,
        });
    }
    execute(
        interpreter,
        args,
        None,
        timeout,
        Some(reporter),
        None,
        Some(Checks {
            resident,
            startup_waits,
        }),
    )
}

/// Only validated runtime paths and the credentials required by the
/// specific service start belong in the private client environment.
pub(crate) struct ContainerClient<'a> {
    pub(crate) home: &'a Path,
    pub(crate) credentials: &'a [(&'a str, &'a str)],
    pub(crate) paths: &'a [(&'static str, std::ffi::OsString)],
}

/// Cleanup keeps the same private configuration after cancellation.
pub(crate) fn run_container(
    interpreter: &Interpreter,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
    reporter: Option<&dyn ModuleReporter>,
    client: ContainerClient<'_>,
) -> Result<Output, ExecError> {
    execute(
        interpreter,
        args,
        input,
        timeout,
        reporter,
        Some(client),
        None,
    )
}

/// Close the observation on every path, including a lost wait handle.
/// Supervisor ownership and the deadline are independent of telemetry.
struct InterpreterObservation<'a> {
    reporter: &'a dyn ModuleReporter,
    reaped: bool,
}

impl Drop for InterpreterObservation<'_> {
    fn drop(&mut self) {
        self.reporter.interpreter_event(if self.reaped {
            InterpreterEvent::Finished
        } else {
            InterpreterEvent::Unconfirmed
        });
    }
}

fn execute(
    interpreter: &Interpreter,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
    reporter: Option<&dyn ModuleReporter>,
    client: Option<ContainerClient<'_>>,
    checks: Option<Checks<'_>>,
) -> Result<Output, ExecError> {
    if reporter.is_some_and(ModuleReporter::is_cancelled) {
        return Err(ExecError::Cancelled);
    }
    // Errors can outlive a session in the signed evidence. Keep the
    // resolved target private just as we do for successful invocations.
    let path = interpreter.reported_path().to_owned();
    let started = Instant::now();

    let mut command = Command::new(&interpreter.path);
    let isolated = reporter.is_some() || client.is_some();
    let observe = reporter.filter(|_| client.is_none());
    if isolated {
        command.process_group(0);
    }
    command.env_clear();
    if let Some(client) = client {
        let home = client.home;
        command
            .envs(client.paths.iter().map(|(key, value)| (*key, value)))
            .envs(client.credentials.iter().copied())
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("DOCKER_CONFIG", home)
            .env("CONTAINERS_CONF", "/dev/null")
            .env("REGISTRY_AUTH_FILE", home.join("auth.json"));
    }
    let mut child = command
        .args(args)
        // A known directory rather than whatever the agent was launched from.
        // `/` because it is the one directory guaranteed to exist and to be
        // root-owned, and because nothing here should be able to reach a
        // relative path at all.
        .current_dir("/")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| ExecError::Spawn {
            path: path.clone(),
            source,
        })?;
    let observation = observe.map(|reporter| {
        reporter.interpreter_event(InterpreterEvent::Started(child.id()));
        InterpreterObservation {
            reporter,
            reaped: false,
        }
    });

    let pipes = match ChildPipes::start(&mut child, input) {
        Ok(pipes) => pipes,
        Err(source) => {
            // A missing worker must never look like an empty pipe. Use the
            // same ownership checks and bounded teardown as an expired child.
            if isolated {
                let _ = wait_for_group(
                    &mut child,
                    reporter,
                    started,
                    Duration::ZERO,
                    &path,
                    checks,
                    observation,
                );
            } else {
                let _ = child.kill();
                reap(&mut child);
            }
            return Err(ExecError::Read { path, source });
        }
    };

    if isolated {
        let status = wait_for_group(
            &mut child,
            reporter,
            started,
            timeout,
            &path,
            checks,
            observation,
        )?;
        return pipes
            .finish(status, started)
            .map_err(|source| ExecError::Read { path, source });
    }

    // Polled rather than waited on, because `wait` has no timeout and a
    // benchmark that hangs is worse than one that fails.
    let poll = Duration::from_millis(5);
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > timeout {
                    timed_out = true;
                    let _ = child.kill();
                    reap(&mut child);
                    break;
                }
                std::thread::sleep(poll);
            }
            Err(source) => {
                let _ = child.kill();
                reap(&mut child);
                return Err(ExecError::Read { path, source });
            }
        }
    }

    if timed_out {
        return Err(ExecError::Timeout {
            path,
            seconds: timeout.as_secs(),
        });
    }
    let status = child.try_wait().ok().flatten().and_then(|s| s.code());
    pipes
        .finish(status, started)
        .map_err(|source| ExecError::Read { path, source })
}

const PIDFD_POLL: u8 = 1;
const WAITID_FALLBACK: u8 = 2;
const CANCEL_INTERVAL: Duration = Duration::from_millis(5);
const STARTUP_FALLBACK_INTERVAL: Duration = Duration::from_micros(250);

fn startup_pidfd(pid: rustix::process::Pid) -> Option<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// The descriptor only wakes the supervisor. Even on readiness, recheck
/// ownership, exit and cancellation through the usual waitid path.
fn poll_startup_exit(fd: &OwnedFd, remaining: Duration) -> rustix::io::Result<()> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    let timeout =
        Timespec::try_from(remaining.min(CANCEL_INTERVAL)).map_err(|_| rustix::io::Errno::INVAL)?;
    poll(&mut fds, Some(&timeout))?;
    if fds[0]
        .revents()
        .intersects(PollFlags::NVAL | PollFlags::ERR)
    {
        return Err(rustix::io::Errno::INVAL);
    }
    Ok(())
}

/// Observe exit without reaping the group leader. Its PID cannot be reused
/// until we have stopped descendants that inherited the pipes or scratch tree.
fn wait_for_group(
    child: &mut std::process::Child,
    reporter: Option<&dyn ModuleReporter>,
    started: Instant,
    timeout: Duration,
    path: &str,
    checks: Option<Checks<'_>>,
    mut observation: Option<InterpreterObservation<'_>>,
) -> Result<Option<i32>, ExecError> {
    use rustix::process::{kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions};
    let pid = Pid::from_child(child);
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let mut next_read = resident::INTERVAL;
    let startup_waits = checks.and_then(|c| c.startup_waits);
    // Only cold starts include the supervisor's wait in the measured value.
    let mut pidfd = startup_waits.and_then(|_| startup_pidfd(pid));
    let mut methods = 0;
    let result = loop {
        match waitid(WaitId::Pid(pid), options) {
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => {
                // ECHILD means the PID no longer belongs to us. Never signal
                // a process group by an identifier that might have been reused.
                let error_result = Err(ExecError::Read {
                    path: path.into(),
                    source: error.into(),
                });
                if error == rustix::io::Errno::CHILD {
                    return error_result;
                }
                break error_result;
            }
            Ok(_) if reporter.is_some_and(ModuleReporter::is_cancelled) => {
                break Err(ExecError::Cancelled)
            }
            Ok(Some(status)) => break Ok(status.exit_status()),
            Ok(None) => {
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    break Err(ExecError::Timeout {
                        path: path.into(),
                        seconds: timeout.as_secs(),
                    });
                }
                if let Some(check) = checks.filter(|_| elapsed >= next_read) {
                    if check.resident.check(child.id()) {
                        break Err(ExecError::ResidentLimit {
                            limit_bytes: check.resident.limit_bytes,
                        });
                    }
                    next_read = elapsed.saturating_add(resident::INTERVAL);
                    // Recheck exit, cancellation and deadline after filesystem I/O.
                    continue;
                }
                let remaining = timeout.saturating_sub(elapsed);
                if startup_waits.is_none() {
                    std::thread::sleep(remaining.min(CANCEL_INTERVAL));
                    continue;
                }
                if let Some(fd) = &pidfd {
                    match poll_startup_exit(fd, remaining) {
                        Ok(()) => methods |= PIDFD_POLL,
                        Err(rustix::io::Errno::INTR) => continue,
                        // A policy may allow pidfd_open but deny poll. Check
                        // the child and deadline again before falling back.
                        Err(_) => pidfd = None,
                    }
                } else {
                    std::thread::sleep(remaining.min(STARTUP_FALLBACK_INTERVAL));
                }
            }
        }
    };
    // A child cannot be the namespace init, but guard the special kill(-1)
    // meaning explicitly before issuing a group signal.
    if pid == Pid::INIT || kill_process_group(pid, Signal::KILL).is_err() {
        let _ = child.kill();
    }
    if let Some(observer) = &observation {
        observer
            .reporter
            .interpreter_event(InterpreterEvent::Reaping);
    }
    let reaped = reap(child);
    if let Some(observer) = &mut observation {
        observer.reaped = reaped;
    }
    drop(observation);
    if let Some(observed) = startup_waits {
        // Include the selected backend even when the first waitid saw exit.
        methods |= if pidfd.is_some() {
            PIDFD_POLL
        } else {
            WAITID_FALLBACK
        };
        observed.fetch_or(methods, Ordering::Relaxed);
    }
    result
}

/// A bounded capture of one child stream.
///
/// `total_bytes` includes discarded bytes, so rendering can distinguish a
/// complete stream from a prefix without retaining the discarded suffix.
struct CapturedOutput {
    prefix: Vec<u8>,
    total_bytes: u64,
}

impl CapturedOutput {
    fn render(self, stream: &str) -> String {
        let mut rendered = String::from_utf8_lossy(&self.prefix).into_owned();
        if self.total_bytes > self.prefix.len() as u64 {
            rendered.push_str(&format!(
                "\n[darcbench: {stream} truncated; captured first {} of {} bytes]\n",
                self.prefix.len(),
                self.total_bytes
            ));
        }
        rendered
    }
}

type PipeResult<T> = std::sync::mpsc::Receiver<std::io::Result<T>>;

/// Every configured pipe needs its own worker. Running a writer or a
/// reader inline could block the supervisor before it checks its deadline.
struct ChildPipes {
    input: Option<PipeResult<()>>,
    stdout: PipeResult<CapturedOutput>,
    stderr: PipeResult<CapturedOutput>,
}

impl ChildPipes {
    fn start(child: &mut std::process::Child, input: Option<&[u8]>) -> std::io::Result<Self> {
        let missing = || std::io::Error::other("missing child pipe");
        let input = if let Some(bytes) = input {
            let mut pipe = child.stdin.take().ok_or_else(missing)?;
            let owned = bytes.to_vec();
            Some(pipe_worker(move || {
                use std::io::Write;
                pipe.write_all(&owned)?;
                pipe.flush()
            })?)
        } else {
            None
        };
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        Ok(Self {
            input,
            stdout: pipe_worker(move || drain(stdout))?,
            stderr: pipe_worker(move || drain(stderr))?,
        })
    }

    fn finish(self, status: Option<i32>, started: Instant) -> std::io::Result<Output> {
        // A failed command can close stdin immediately. Preserve that exit
        // status and its diagnostics. For a successful exit require the
        // entire input to have reached the pipe and both readers to see EOF.
        if let (Some(0), Some(input)) = (status, self.input) {
            receive_pipe(input)?;
        }
        Ok(Output {
            stdout: receive_pipe(self.stdout)?.render("stdout"),
            stderr: receive_pipe(self.stderr)?.render("stderr"),
            status,
            elapsed: started.elapsed(),
        })
    }
}

fn pipe_worker<T: Send + 'static>(
    task: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<PipeResult<T>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("darcbench-child-io".into())
        .spawn(move || {
            // The supervisor may already have killed the child or given up.
            let _ = sender.send(task());
        })?;
    Ok(receiver)
}

fn receive_pipe<T>(receiver: PipeResult<T>) -> std::io::Result<T> {
    use std::sync::mpsc::RecvTimeoutError;
    receiver
        .recv_timeout(DRAIN_GRACE)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "child pipe did not close")
            }
            RecvTimeoutError::Disconnected => std::io::Error::other("child I/O worker stopped"),
        })?
}

/// Keep consuming once the prefix is full so the child cannot deadlock on
/// a full pipe. Small replies need only the first chunk of storage.
fn drain(mut stream: impl std::io::Read) -> std::io::Result<CapturedOutput> {
    let mut chunk = [0u8; 16 * 1024];
    let mut prefix = Vec::with_capacity(chunk.len());
    let mut total_bytes = 0u64;
    loop {
        let read = match stream.read(&mut chunk) {
            Ok(0) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
            Ok(read) => read,
        };
        total_bytes = total_bytes.saturating_add(read as u64);
        let retained = (MAX_CAPTURED_OUTPUT_BYTES - prefix.len()).min(read);
        prefix.extend_from_slice(&chunk[..retained]);
    }
    Ok(CapturedOutput {
        prefix,
        total_bytes,
    })
}

/// Waits for a killed child, but not forever.
///
/// Leaves it unreaped if it will not die - a zombie is a bounded, visible cost
/// and a blocked agent is not.
fn reap(child: &mut std::process::Child) -> bool {
    let deadline = Instant::now() + REAP_GRACE;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Err(_) => return false,
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    false
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::module::NullReporter;

    fn runtime_fixture() -> (Interpreter, PathBuf) {
        let interpreter = Interpreter {
            path: "/bin/sh".into(),
        };
        let nonce = darcbench_protocol::RunId::try_new().unwrap();
        let scratch = std::env::temp_dir().join(format!("darcbench-test-{nonce}"));
        (interpreter, scratch)
    }

    #[test]
    fn duration_estimates_include_all_cold_starts_and_confirmation_probes() {
        let params = ModuleParams::for_profile(darcbench_protocol::Profile::Quick);
        // Six repetitions, six workloads, one description. Each cold-start
        // batch invokes eight interpreters. All times rounded up to seconds.
        assert_eq!(estimated_seconds(&params, 6, 0), 39);
        assert_eq!(estimated_seconds(&params, 6, 2), 44);
        assert_eq!(estimated_seconds(&params, 0, 0), 13);
    }

    #[test]
    fn runtime_contract_never_exports_diagnostics_or_paths() {
        let (shell, dir) = runtime_fixture();
        let reporter = NullReporter::default();
        for body in [
            "echo \"private-message $0\" >&2; exit 3",
            "echo \"private-message $0\"",
            r#"echo '{"kind":"describe","version":"/home/private-message"}'"#,
            r#"echo '{"kind":"error","message":"private-message"}'"#,
        ] {
            let script = ScriptFile::write(&dir, "probe", body).unwrap();
            let invocation =
                Invocation::new(&shell, &script, Duration::from_secs(2), &reporter, u64::MAX);
            for error in [
                invocation.describe(&["version"], &[]).unwrap_err(),
                invocation
                    .measure::<serde_json::Value>("test", 1)
                    .unwrap_err(),
            ] {
                let text = error.to_string();
                assert!(!text.contains("private-message"), "{text}");
                assert!(!text.contains(dir.to_str().unwrap()), "{text}");
            }
        }
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn runtime_contract_accepts_notices_but_checks_action_workload_count_and_elapsed() {
        let (shell, dir) = runtime_fixture();
        let reporter = NullReporter::default();
        let body = r#"
            echo "startup notice"
            case "$1" in
              describe) echo '{"kind":"describe","version":"1.2.3","zts":false}';;
              wrong) echo '{"kind":"noop"}';;
              zero) echo '{"kind":"measure","workload":"zero","ops":3,"elapsed_ms":0}';;
              *) echo '{"kind":"measure","workload":"test","ops":3,"elapsed_ms":5,"checksum":123}';;
            esac
        "#;
        let script = ScriptFile::write(&dir, "probe", body).unwrap();
        let invocation =
            Invocation::new(&shell, &script, Duration::from_secs(2), &reporter, u64::MAX);
        let description = invocation.describe(&["version"], &["zts"]).unwrap();
        assert_eq!(description["version"], "1.2.3");
        assert!(invocation.describe(&["version"], &["missing"]).is_err());
        let result: serde_json::Value = invocation.measure("test", 3).unwrap();
        assert_eq!(result["checksum"], 123);
        for (arg, count) in [("wrong", 3), ("zero", 3), ("other", 3), ("test", 5)] {
            assert!(invocation.measure::<serde_json::Value>(arg, count).is_err());
        }
        assert_eq!(invocation.startup_wait_method(), "unobserved");
        assert_eq!(invocation.cold_start().0, 0.0);
        drop(script);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn cold_start_includes_the_batch_and_reports_changes_in_wait_method() {
        let (shell, dir) = runtime_fixture();
        let script = ScriptFile::write(&dir, "probe", r#"echo '{"kind":"noop"}'"#).unwrap();
        let reporter = NullReporter::default();
        let invocation =
            Invocation::new(&shell, &script, Duration::from_secs(2), &reporter, u64::MAX);
        let (value, elapsed) = invocation.cold_start();
        assert!(value > 0.0);
        assert_eq!(value * f64::from(COLD_STARTS), elapsed);
        assert!(matches!(
            invocation.startup_wait_method(),
            "pidfd_poll" | "waitid_250us" | "mixed"
        ));
        // A later change of backend must not overwrite an earlier observation.
        invocation
            .startup_waits
            .fetch_or(WAITID_FALLBACK, Ordering::Relaxed);
        invocation
            .startup_waits
            .fetch_or(PIDFD_POLL, Ordering::Relaxed);
        assert_eq!(invocation.startup_wait_method(), "mixed");
        drop(script);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn runtime_contract_timeout_aborts_repetitions_even_on_the_last_batch() {
        let (shell, dir) = runtime_fixture();
        let script = ScriptFile::write(&dir, "probe", "exec /bin/sleep 2").unwrap();
        let reporter = NullReporter::default();
        let mut params = ModuleParams::for_profile(darcbench_protocol::Profile::Quick);
        params.warmup_reps = 0;
        for measured in [1, 4] {
            params.measured_reps = measured;
            let invocation = Invocation::new(
                &shell,
                &script,
                Duration::from_millis(80),
                &reporter,
                u64::MAX,
            );
            let mut attempts = 0;
            let result = invocation.repetitions(&params, "startup.cold", "ms", 0.0, 1.0, |_| {
                attempts += 1;
                invocation.cold_start()
            });
            assert_eq!(attempts, 1);
            assert!(
                matches!(result, Err(ModuleError::Workload(message)) if message.contains("timed out"))
            );
        }
        params.measured_reps = 1;
        let invocation =
            Invocation::new(&shell, &script, Duration::from_secs(1), &reporter, u64::MAX);
        let result = invocation.repetitions(&params, "test", "ms", 0.0, 1.0, |_| {
            reporter.cancel();
            (0.0, 0.0)
        });
        assert!(matches!(result, Err(ModuleError::Cancelled)));
        drop(script);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn resident_stop_prevents_further_repetitions_and_cold_starts() {
        let (shell, dir) = runtime_fixture();
        let script = ScriptFile::write(&dir, "probe", "exec /bin/sleep 2").unwrap();
        let mut params = ModuleParams::for_profile(darcbench_protocol::Profile::Quick);
        params.warmup_reps = 0;
        for measured in [1, 4] {
            params.measured_reps = measured;
            let reporter = Supervision::default();
            let invocation = Invocation::new(&shell, &script, Duration::from_secs(1), &reporter, 1);
            let mut attempts = 0;
            let result = invocation.repetitions(&params, "startup.cold", "ms", 0.0, 1.0, |_| {
                attempts += 1;
                invocation.cold_start()
            });
            assert_eq!(attempts, 1);
            assert!(matches!(result, Err(ModuleError::Workload(message))
                if message.contains("resident memory") && !message.contains('/')));
            assert!(matches!(
                invocation.describe(&[], &[]),
                Err(ModuleError::Precondition(_))
            ));
            assert_eq!(invocation.resident.summary()["observations"], 1);
            assert!(matches!(
                reporter.events.lock().unwrap().as_slice(),
                [
                    InterpreterEvent::Started(_),
                    InterpreterEvent::Reaping,
                    InterpreterEvent::Finished
                ]
            ));
        }
        drop(script);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn runtime_contract_retains_failed_attempts_but_summarizes_only_valid_measurements() {
        let (shell, dir) = runtime_fixture();
        let script = ScriptFile::write(&dir, "probe", "").unwrap();
        let reporter = NullReporter::default();
        let invocation =
            Invocation::new(&shell, &script, Duration::from_secs(1), &reporter, u64::MAX);
        let mut params = ModuleParams::for_profile(darcbench_protocol::Profile::Quick);
        params.warmup_reps = 1;
        params.measured_reps = 6;
        let mut sequence = [50.0, 2.0, 0.0, 2.0, 100.0, 2.0, 2.0].into_iter();
        let outcome = invocation
            .repetitions(&params, "test", "ms", 0.0, 1.0, |_| {
                let value = sequence.next().unwrap();
                if value == 0.0 {
                    std::thread::sleep(Duration::from_millis(1));
                    (0.0, 0.0)
                } else {
                    (value, 250.0)
                }
            })
            .unwrap();
        let mut metrics = Vec::new();
        let mut warnings = Vec::new();
        push_metric(
            &mut metrics,
            &mut warnings,
            "test",
            "Test",
            "ms",
            Direction::LowerIsBetter,
            outcome,
        );
        let metric = &metrics[0];
        assert_eq!(metric.samples.len(), 7);
        assert!(metric.samples[0].warmup);
        let failed = &metric.samples[2];
        assert_eq!(failed.rep, 1);
        assert!(!failed.warmup);
        assert_eq!(failed.value, 0.0);
        assert!(failed.duration_ms > 0.0);
        assert_eq!(metric.summary.n, 5);
        assert_eq!(metric.value, 2.0);
        assert!(metric.summary.cv.unwrap() > 0.20);
        assert!(!metric.summary.is_unstable(0.20));
        assert!(warnings
            .iter()
            .any(|warning| warning.code == WarningCode::ValidationFailed
                && warning.message.contains("excluded from the summary")));
        drop(script);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn runtime_contract_uses_isolated_scratch_and_removes_only_its_own_tree() {
        let (_, dir) = runtime_fixture();
        let left = ScriptFile::write(&dir, "bench.cjs", "left").unwrap();
        let right = ScriptFile::write(&dir, "bench.cjs", "right").unwrap();
        assert_ne!(left.directory, right.directory);
        let work = left.directory.join("darcbench-node-work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("mod1.cjs"), "generated").unwrap();
        std::os::unix::fs::symlink(&right.directory, work.join("link")).unwrap();
        let error = ScriptFile::write(&work.join("link"), "probe", "").unwrap_err();
        assert!(!error.to_string().contains(dir.to_str().unwrap()));
        assert!(ScriptFile::write(&dir, "../escape", "").is_err());
        drop(left);
        assert!(!work.exists());
        assert_eq!(std::fs::read_to_string(&right.path).unwrap(), "right");
        drop(right);
        std::fs::remove_dir(dir).unwrap();
    }

    #[derive(Default)]
    struct Supervision {
        cancel: NullReporter,
        events: std::sync::Mutex<Vec<InterpreterEvent>>,
    }

    impl ModuleReporter for Supervision {
        fn sample(&self, _: &str, _: &str, _: u32, _: bool, _: f64, _: f64, _: f64) {}
        fn warn(&self, _: Warning) {}
        fn is_cancelled(&self) -> bool {
            self.cancel.is_cancelled()
        }
        fn interpreter_event(&self, event: InterpreterEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[test]
    fn dropping_supervision_before_a_consuming_wait_never_confirms_a_handover() {
        let reporter = Supervision::default();
        drop(InterpreterObservation {
            reporter: &reporter,
            reaped: false,
        });
        let events = reporter.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], InterpreterEvent::Unconfirmed);
    }

    #[test]
    fn runtime_contract_stops_the_group_on_timeout_cancel_and_normal_exit() {
        // A second process would create a marker if it survived its leader.
        // Wait for a ready marker before cancelling, never race the spawn.
        let (shell, dir) = runtime_fixture();
        let script = ScriptFile::write(
            &dir,
            "child",
            r#"
            (/bin/sleep 0.5; echo orphan > "$0.$1.orphan") &
            echo ready > "$0.$1.ready"
            if [ "$1" != success ]; then /bin/sleep 3; fi
        "#,
        )
        .unwrap();
        let modes = ["timeout", "cancel", "resident", "success"];
        for mode in modes {
            let reporter = Supervision::default();
            let ready = script.directory.join(format!("child.{mode}.ready"));
            let timeout = if mode == "timeout" {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(2)
            };
            let result = std::thread::scope(|scope| {
                if mode == "cancel" {
                    scope.spawn(|| {
                        let deadline = Instant::now() + Duration::from_secs(1);
                        while !ready.exists() && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        reporter.cancel.cancel();
                    });
                }
                run_cancellable(
                    &shell,
                    &[script.path.to_str().unwrap(), mode],
                    timeout,
                    &reporter,
                    &ResidentWatch::new(if mode == "resident" { 1 } else { u64::MAX }),
                    Some(&AtomicU8::new(0)),
                )
            });
            assert!(ready.exists(), "the child must have started");
            use InterpreterEvent::{Finished, Reaping, Started};
            assert!(
                matches!(
                    reporter.events.lock().unwrap().as_slice(),
                    [Started(pid), Reaping, Finished] if *pid > 1
                ),
                "{mode}"
            );
            match mode {
                "timeout" => assert!(matches!(result, Err(ExecError::Timeout { .. }))),
                "cancel" => assert!(matches!(result, Err(ExecError::Cancelled))),
                "resident" => assert!(matches!(
                    result,
                    Err(ExecError::ResidentLimit { limit_bytes: 1 })
                )),
                _ => assert!(result.unwrap().succeeded()),
            }
        }
        std::thread::sleep(Duration::from_millis(600));
        for mode in modes {
            assert!(
                !script
                    .directory
                    .join(format!("child.{mode}.orphan"))
                    .exists(),
                "{mode}"
            );
        }
        drop(script);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn runtime_contract_stops_before_spawn_and_uses_only_private_container_configuration() {
        let reporter = Supervision::default();
        let missing = Interpreter {
            path: "/nonexistent/private-marker".into(),
        };
        assert!(matches!(
            run_cancellable(&missing, &[], Duration::from_secs(1), &reporter, &ResidentWatch::new(u64::MAX), None),
            Err(ExecError::Spawn { path, .. }) if path == "[redacted]"
        ));
        reporter.cancel.cancel();
        assert!(matches!(
            run_cancellable(
                &missing,
                &[],
                Duration::from_secs(1),
                &reporter,
                &ResidentWatch::new(u64::MAX),
                None
            ),
            Err(ExecError::Cancelled)
        ));
        assert!(reporter.events.lock().unwrap().is_empty());
        let env = Interpreter {
            path: "/usr/bin/env".into(),
        };
        let home = Path::new("/private/container");
        let client = ContainerClient {
            home,
            credentials: &[],
            paths: &[],
        };
        let container = Supervision::default();
        let output = run_container(
            &env,
            &[],
            None,
            Duration::from_secs(2),
            Some(&container),
            client,
        )
        .unwrap();
        assert!(container.events.lock().unwrap().is_empty());
        let mut variables: Vec<_> = output.stdout.lines().collect();
        variables.sort_unstable();
        assert_eq!(
            variables,
            [
                "CONTAINERS_CONF=/dev/null",
                "DOCKER_CONFIG=/private/container",
                "HOME=/private/container",
                "REGISTRY_AUTH_FILE=/private/container/auth.json",
                "XDG_CONFIG_HOME=/private/container",
            ]
        );
    }

    /// A directory symlink somebody else controls chooses which binary an
    /// allow-listed name resolves to, and the resolved-path walk cannot see it.
    #[test]
    fn a_non_root_symlink_on_the_way_to_a_name_is_refused() {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-chain-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();

        // The condition being guarded against is a link and a directory owned
        // by uid != 0. Run as an ordinary user, creating them is enough. Run as
        // root - a container, a devcontainer, CI under sudo - they are owned by
        // root and correctly accepted, so hand them to `nobody` to construct
        // the same condition rather than assume who runs the suite.
        if std::fs::symlink_metadata(&dir).unwrap().uid() == 0 {
            const NOBODY: u32 = 65_534;
            for path in [dir.join("link"), dir.join("real")] {
                std::os::unix::fs::lchown(&path, Some(NOBODY), None).unwrap();
            }
        }

        let error = check_unresolved_chain(&dir.join("link").join("php"))
            .expect_err("a non-root symlink in the chain must be refused");
        assert!(
            error.contains("symlink") && error.contains("retarget"),
            "the message must name the symlink and say why it matters: {error}"
        );

        // A plain directory owned by the same non-root user is also refused,
        // but as a directory - the two branches must not be confused, because
        // the fix an operator applies differs.
        let error = check_unresolved_chain(&dir.join("real").join("php"))
            .expect_err("a non-root directory in the chain must be refused");
        assert!(
            !error.contains("symlink") && error.contains("redirect"),
            "a directory must not be reported as a symlink: {error}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_that_does_not_exist_is_not_a_rejection() {
        let (found, rejections) = discover(&["/nonexistent/definitely/not/here"]);
        assert!(found.is_none());
        assert!(
            rejections.is_empty(),
            "absence is the normal case for most of an allow-list; only an unsafe path is a \
             finding"
        );
    }

    /// The check that matters: a binary anyone can rewrite is never executed,
    /// however plausible its path looks.
    #[test]
    fn a_writable_binary_is_rejected_with_a_reason() {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-exec-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let planted = dir.join("php");
        std::fs::write(&planted, b"#!/bin/sh\necho pwned\n").unwrap();
        std::fs::set_permissions(
            &planted,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o777),
        )
        .unwrap();

        let (found, rejections) = discover(&[planted.to_str().unwrap()]);
        assert!(found.is_none(), "a world-writable binary must never be run");
        assert_eq!(rejections.len(), 1);
        let reason = &rejections[0].reason;
        assert!(
            reason.contains("writable") || reason.contains("uid"),
            "the rejection must say what was wrong: {reason}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory is as good as the file in it.
    #[test]
    fn a_writable_parent_directory_is_rejected_even_when_the_binary_is_not() {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-exec-parent-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // `std::env::temp_dir()` is `/tmp`, which is world-writable with the
        // sticky bit - exactly the shape this check exists to catch.
        let binary = dir.join("php");
        std::fs::write(&binary, b"x").unwrap();
        std::fs::set_permissions(
            &binary,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();

        let (found, rejections) = discover(&[binary.to_str().unwrap()]);
        assert!(found.is_none());
        assert_eq!(rejections.len(), 1, "{rejections:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The positive case, against something every Linux host has.
    #[test]
    fn a_root_owned_system_binary_passes_and_runs_with_a_cleared_environment() {
        let (found, _) = discover(&["/bin/sh", "/usr/bin/sh"]);
        let Some(shell) = found else {
            // A host without /bin/sh is not one this suite runs on, but the
            // test declines to fail for the wrong reason.
            return;
        };

        let output = run(&shell, &["-c", "echo ok; env"], Duration::from_secs(5)).unwrap();
        assert!(output.succeeded(), "{output:?}");
        assert!(output.stdout.starts_with("ok"));
        // The environment must not have been inherited. `env` in a cleared
        // environment prints nothing beyond what the shell itself sets.
        for leaked in ["DARCBENCH_HOME=", "PHP_INI_SCAN_DIR=", "NODE_OPTIONS="] {
            assert!(
                !output.stdout.contains(leaked),
                "`{leaked}` reached the child; the environment is cleared, not filtered"
            );
        }
    }

    /// A child that will not finish is killed, not waited on forever.
    #[test]
    fn a_child_that_hangs_is_killed_rather_than_waited_on() {
        let (found, _) = discover(&["/bin/sh", "/usr/bin/sh"]);
        let Some(shell) = found else { return };

        let started = Instant::now();
        let error = run(&shell, &["-c", "sleep 30"], Duration::from_millis(300))
            .expect_err("a hanging child must not be waited on");
        assert!(matches!(error, ExecError::Timeout { .. }), "{error:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the timeout must actually bound the wait, took {:?}",
            started.elapsed()
        );
    }

    /// The classic bug in this shape of code: piped output nobody reads fills
    /// the pipe buffer, the child blocks in `write`, and a working program is
    /// reported as a timeout.
    #[test]
    fn a_child_that_writes_more_than_a_pipe_buffer_is_not_reported_as_a_timeout() {
        let (found, _) = discover(&["/bin/sh", "/usr/bin/sh"]);
        let Some(shell) = found else { return };

        // 200 KiB, comfortably past the 64 KiB pipe buffer, on each stream in
        // turn - the two have independent buffers, so either alone is enough to
        // deadlock a reader-less parent.
        for stream in ["1", "2"] {
            let script = format!(
                "i=0; while [ $i -lt 200 ]; do printf '%1024s' '' >&{stream}; i=$((i+1)); done"
            );
            let output = run(&shell, &["-c", &script], Duration::from_secs(10))
                .unwrap_or_else(|error| panic!("stream {stream} deadlocked: {error}"));
            assert!(output.succeeded(), "stream {stream}: {output:?}");
            let produced = if stream == "1" {
                output.stdout.len()
            } else {
                output.stderr.len()
            };
            assert!(
                produced >= 200 * 1024,
                "stream {stream} produced only {produced} bytes"
            );
        }
    }

    fn assert_large_stream_is_bounded(stream: &str, stream_name: &str) {
        let (found, _) = discover(&["/bin/sh", "/usr/bin/sh"]);
        let Some(shell) = found else { return };

        let extra_bytes = 64 * 1024;
        let chunks = (MAX_CAPTURED_OUTPUT_BYTES + extra_bytes) / 1024;
        let script = format!(
            "i=0; while [ $i -lt {chunks} ]; do printf '%1024s' '' >&{stream}; i=$((i+1)); done"
        );
        let output = run(&shell, &["-c", &script], Duration::from_secs(10))
            .unwrap_or_else(|error| panic!("large {stream_name} failed: {error}"));
        assert!(output.succeeded(), "{stream_name}: {output:?}");

        let captured = if stream == "1" {
            &output.stdout
        } else {
            &output.stderr
        };
        let expected_total = chunks * 1024;
        let marker = format!(
            "[darcbench: {stream_name} truncated; captured first {} of {expected_total} bytes]",
            MAX_CAPTURED_OUTPUT_BYTES
        );
        assert!(captured.len() >= MAX_CAPTURED_OUTPUT_BYTES);
        assert!(
            captured.as_bytes()[..MAX_CAPTURED_OUTPUT_BYTES]
                .iter()
                .all(|byte| *byte == b' '),
            "{stream_name} did not preserve the complete bounded prefix"
        );
        assert!(
            captured.ends_with(&format!("\n{marker}\n")),
            "{stream_name} did not report truncation explicitly: {}",
            &captured[captured.len().saturating_sub(160)..]
        );
        assert!(
            captured.len() <= MAX_CAPTURED_OUTPUT_BYTES + marker.len() + 2,
            "{stream_name} retained {} bytes despite a {}-byte limit",
            captured.len(),
            MAX_CAPTURED_OUTPUT_BYTES
        );
    }

    #[test]
    fn oversized_stdout_is_drained_but_retained_only_to_the_limit() {
        assert_large_stream_is_bounded("1", "stdout");
    }

    #[test]
    fn oversized_stderr_is_drained_but_retained_only_to_the_limit() {
        assert_large_stream_is_bounded("2", "stderr");
    }

    #[test]
    fn interrupted_reads_resume_but_a_read_error_never_becomes_eof() {
        use std::io::{Error, ErrorKind, Read};
        struct Reader(u8);
        impl Read for Reader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => Err(ErrorKind::Interrupted.into()),
                    2 => {
                        buf[0] = b'x';
                        Ok(1)
                    }
                    _ => Err(Error::other("incomplete pipe")),
                }
            }
        }

        assert!(matches!(drain(Reader(0)), Err(e) if e.kind() == ErrorKind::Other));
        let empty = drain(std::io::empty()).unwrap();
        assert_eq!(empty.total_bytes, 0);
        assert!(empty.render("stdout").is_empty());
        let (send, recv) = std::sync::mpsc::channel::<std::io::Result<()>>();
        drop(send);
        assert!(receive_pipe(recv).is_err());
    }

    #[test]
    fn incomplete_input_prevents_success_but_preserves_a_failed_command() {
        let (shell, _) = runtime_fixture();
        let input = vec![b'x'; 2 * 1024 * 1024];
        let invoke = |script: &str| {
            run_with_stdin(
                &shell,
                &["-c", script],
                Some(&input),
                Duration::from_secs(10),
            )
        };
        let complete = invoke("wc -c").unwrap();
        assert!(complete.succeeded());
        assert_eq!(complete.stdout.trim(), input.len().to_string());
        assert!(matches!(
            invoke("exec 0<&-; echo ok"),
            Err(ExecError::Read { source, .. }) if source.kind() == std::io::ErrorKind::BrokenPipe
        ));
        let failed = invoke("exec 0<&-; echo failure >&2; exit 37").unwrap();
        assert_eq!(failed.status, Some(37));
        assert_eq!(failed.stderr.trim(), "failure");
    }

    /// A pipe reaches EOF when every write end closes, including one a
    /// grandchild inherited - so "the child exited" does not bound the read.
    #[test]
    fn an_orphan_holding_the_pipe_cannot_hold_the_agent() {
        let (found, _) = discover(&["/bin/sh", "/usr/bin/sh"]);
        let Some(shell) = found else { return };

        let started = Instant::now();
        // The shell exits immediately; the backgrounded sleep inherits stdout
        // and keeps the write end open for ten seconds.
        let output = run(
            &shell,
            &["-c", "sleep 10 & echo done"],
            Duration::from_secs(2),
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "an orphan held the agent for {:?}",
            started.elapsed()
        );
        assert!(matches!(
            output,
            Err(ExecError::Read { source, .. }) if source.kind() == std::io::ErrorKind::TimedOut
        ));
    }

    /// The rejection list is a security advisory, so it must not stop at the
    /// first usable interpreter.
    #[test]
    fn an_unsafe_candidate_after_a_safe_one_is_still_reported() {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-exec-scan-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let planted = dir.join("php");
        std::fs::write(&planted, b"x").unwrap();

        let (found, rejections) = discover(&["/bin/sh", planted.to_str().unwrap()]);
        if found.is_none() {
            // No /bin/sh: the ordering this test is about does not arise.
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        assert_eq!(
            rejections.len(),
            1,
            "a writable candidate after the chosen one must still be reported: {rejections:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The script is what the interpreter is told to run, so the write must be
    /// as careful as the interpreter check.
    ///
    /// This test exists because the fix for it was written, described in a
    /// commit message, and silently not applied - a string replacement missed
    /// and nothing failed. A property that only a commit message asserts is not
    /// a property.
    /// A message a human reads must not carry a username into a signed bundle.
    ///
    /// `docs/PRIVACY.md` lists "usernames, paths inside home directories" as
    /// never collected. The scratch directory is under `$HOME` whenever the
    /// agent is not root, so any precondition failure naming it breached that -
    /// and bundles are signed, so the leak is not editable after the fact.
    ///
    /// Found by scanning the first field corpus before publishing it, in a
    /// `node.runtime` refusal reading
    /// `/home/ubuntu/.local/state/darcbench/scratch`.
    #[test]
    fn a_path_under_a_home_directory_is_elided_before_it_reaches_a_message() {
        use std::path::PathBuf;
        for (raw, expected) in [
            (
                "/home/ubuntu/.local/state/darcbench/scratch",
                "~/.local/state/darcbench/scratch",
            ),
            ("/home/alice", "~"),
            (
                "/root/.local/state/darcbench/scratch",
                "~/.local/state/darcbench/scratch",
            ),
            ("/root", "~"),
            // Not a home directory: left exactly as it is, because eliding it
            // would make the message wrong rather than private.
            ("/var/lib/darcbench/scratch", "/var/lib/darcbench/scratch"),
            ("/home", "/home"),
            ("/rootfs/x", "/rootfs/x"),
            ("/tmp/scratch", "/tmp/scratch"),
        ] {
            assert_eq!(elide_home(&PathBuf::from(raw)), expected, "eliding {raw}");
        }

        // The property that matters, stated directly: no output of this
        // function may contain a username.
        for raw in ["/home/ubuntu/x", "/home/dave/y", "/root/z"] {
            let shown = elide_home(&PathBuf::from(raw));
            assert!(
                !shown.contains("/home/") && !shown.starts_with("/root"),
                "{raw} rendered as {shown}, which still names a home directory"
            );
        }
    }

    #[test]
    fn the_script_refuses_a_planted_symlink_and_is_never_briefly_readable() {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-script-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Owned by us and writable only by us, which is what a real scratch
        // directory looks like.
        std::fs::set_permissions(
            &dir,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        )
        .unwrap();

        // The mode must be right the moment the file exists, not after a chmod.
        let script = ScriptFile::write(&dir, "probe.txt", "content").unwrap();
        let mode = std::fs::metadata(&script.path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "created mode was {mode:o}");
        drop(script);
        assert!(!dir.join("probe.txt").exists());

        // A symlink planted at the path must be refused, never followed. Before
        // the fix this wrote *through* the link and clobbered the target.
        let victim = dir.join("victim");
        std::fs::write(&victim, b"do not touch").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("probe.txt")).unwrap();
        let refused = ScriptFile::write(&dir, "probe.txt", "content");
        // Either the symlink was removed and a fresh file created, or the open
        // was refused - both are safe. What must never happen is the victim
        // being overwritten.
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not touch",
            "the write followed a symlink and clobbered another file"
        );
        drop(refused);

        // A scratch directory anyone can write is refused outright: whoever can
        // write it chooses what the interpreter executes.
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::set_permissions(
            &shared,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o777),
        )
        .unwrap();
        let error = ScriptFile::write(&shared, "probe.txt", "content")
            .expect_err("a world-writable scratch directory must be refused");
        let refusal = error.to_string();
        assert!(
            refusal.contains("writable") && refusal.contains("T-EXEC"),
            "the refusal must say why and point at the reasoning: {refusal}"
        );

        // The agent must not create a directory its own check then refuses.
        //
        // Found in the field: a `deep` run as an ordinary user failed
        // `node.runtime` on a host that had Node installed, with "the scratch
        // directory `/home/ubuntu/.local/state/darcbench/scratch` is
        // group-writable (mode 775)". Nobody set it to 775 - `create_dir_all`
        // applies the process umask, Ubuntu ships 002 for a user with a private
        // group, and the check refused what the creation had just produced.
        //
        // The umask is set here because that is the actual mechanism. Asserting
        // `0700` alone would have passed against the broken code on any machine
        // whose umask happened to be 022, which is every developer's.
        //
        // `umask` is process-wide and these tests run as threads in one
        // process, so it is restored on the next line rather than at the end of
        // the test. Nothing else here depends on it: every other directory in
        // this file is either chmod-ed explicitly after creation or created by
        // the function under test, which now sets its own mode.
        let umask_dir = dir.join("umask");
        let previous = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o002));
        let created = ScriptFile::write(&umask_dir, "probe.txt", "content");
        rustix::process::umask(previous);
        let created = created.expect("a scratch directory the agent creates must be usable");
        let mode = std::fs::metadata(&umask_dir).unwrap().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "scratch must be created 0700 whatever the umask, got {mode:o}"
        );
        drop(created);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_nonzero_exit_is_reported_rather_than_treated_as_success() {
        let (found, _) = discover(&["/bin/sh", "/usr/bin/sh"]);
        let Some(shell) = found else { return };
        let output = run(&shell, &["-c", "exit 3"], Duration::from_secs(5)).unwrap();
        assert!(!output.succeeded());
        assert_eq!(output.status, Some(3));
    }
}
