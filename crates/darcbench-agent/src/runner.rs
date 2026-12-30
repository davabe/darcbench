//! Run orchestration: lifecycle, event emission, telemetry and finalisation.
//!
//! # Single run at a time
//!
//! The agent refuses to start a second run while one is in flight. Two
//! benchmarks sharing a machine measure each other, and a suite that lets you
//! do that by accident produces numbers nobody can defend.
//!
//! # Cancellation
//!
//! Cancellation is cooperative and always leaves the run in a consistent
//! terminal state. A cancelled run still produces a bundle - one marked
//! `Invalid` with an `Interrupted` reason - because "the operator stopped it"
//! is itself a fact worth recording, and because half-written state is worse
//! than a clearly-labelled incomplete result.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::index::RunIndex;
use crate::memory_scope::MemoryScope;
use crate::preflight::LoadGuard;
use darcbench_inventory::cpu::{CpuAllocation, CpuBudget, CpuInfo, CpuQuota};
#[cfg(test)]
use darcbench_inventory::platform::Scope;
use darcbench_inventory::{Inventory, TelemetrySampler, TelemetrySnapshot};
use darcbench_modules::module::{InterpreterEvent, ModuleReporter};
use darcbench_modules::{MachineFacts, ModuleError, ModuleOutput, ModuleParams, Registry};
use darcbench_protocol::events::{
    Envelope, Event, Heartbeat, ModuleCompletedEvent, ModuleFailedEvent, ModuleLifecycle,
    ModuleSampleEvent, ModuleWarningEvent, PreflightStarted, ReportGenerated, RunCompleted,
    RunCreated, TelemetryEvent,
};
use darcbench_protocol::metrics::{ModuleResult, ModuleStatus, Warning, WarningCode};
use darcbench_protocol::{
    ModuleId, ModuleRef, Profile, ResultState, RunId, RunState, RunSummary, ENDURANCE_MAX_MINUTES,
    ENDURANCE_MIN_MINUTES, PROTOCOL_VERSION,
};
use darcbench_report::bundle::{Bundle, BundleMeta, CycleWindow, RunRecord};
use darcbench_report::telemetry_series::TelemetrySeries;
use darcbench_report::{validate_bundle, AgentKey};
use darcbench_scoring::{ProvisionalScores, ScoringModel};
use tokio::sync::{broadcast, watch};

use crate::config::StatePath;

pub(crate) const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many past events are retained for replay to a reconnecting client.
///
/// Sized to comfortably cover a full quick run so a browser that reconnects
/// mid-run can rebuild complete state. Beyond this, a client is told to refetch
/// the run rather than being handed a silently truncated prefix.
pub(crate) const REPLAY_BUFFER: usize = 4096;

/// Telemetry sampling interval. See `docs/BENCHMARK-METHODOLOGY.md`:
/// the observer is part of the system under test, so this is deliberately slow.
const TELEMETRY_INTERVAL_MS: u64 = 1000;

/// The complete, ordered event stream, kept independently of the replay buffer.
///
/// Two encodings of the same events, both built incrementally as they are
/// emitted, because the two consumers need different bytes:
///
/// * `ndjson` is what `events.ndjson` contains, in the wire encoding a
///   consumer replays from.
/// * `digest` is a running SHA-256 over the *canonical* (DCJ/1) form, which is
///   what a signature can be checked against independently of formatting.
///
/// Keep the exact wire bytes in memory. On multi-cycle runs, compact
/// completed blocks between passes. Capacity planning always uses the
/// uncompressed size, including every sample and result.
#[derive(Debug)]
struct EventRecord {
    ndjson: crate::event_bytes::EventBytes,
    digest: sha2::Sha256,
    failed: bool,
}

impl EventRecord {
    fn new() -> Self {
        use sha2::Digest;
        Self {
            ndjson: Default::default(),
            digest: sha2::Sha256::new(),
            failed: false,
        }
    }

    /// Write directly into the log, keeping its last complete line on error.
    fn append_line(&mut self, value: &impl serde::Serialize) -> serde_json::Result<()> {
        let result = self.ndjson.append_line(value);
        self.failed |= result.is_err();
        result
    }

    fn append(&mut self, envelope: &Envelope) {
        use sha2::Digest;
        // A failure here is a bug in the event types, not a runtime condition,
        // and dropping the event from the record while it stays in the replay
        // buffer would be the one outcome worse than either. Both encodings are
        // therefore attempted independently and a failure is loud.
        if let Err(error) = self.append_line(envelope) {
            tracing::error!(%error, seq = envelope.seq, "event could not be encoded");
        }
        match darcbench_report::canonical_json(envelope) {
            Ok(bytes) => {
                self.digest.update(&bytes);
                self.digest.update(b"\n");
            }
            Err(error) => {
                self.failed = true;
                tracing::error!(%error, seq = envelope.seq, "event could not be canonicalised");
            }
        }
    }

    /// The digest as of now, without consuming the running state.
    ///
    /// Cloned rather than finalised because the stream continues: this is taken
    /// part-way through finalisation, and the events that announce the bundle
    /// cannot be covered by a digest the bundle carries.
    fn digest_so_far(&self) -> String {
        use sha2::Digest;
        format!("sha256:{}", hex::encode(self.digest.clone().finalize()))
    }
}

/// Finished runs kept resident after their bundle is on disk.
///
/// Small on purpose. Everything an evicted run can be asked for - summary,
/// bundle, report, event stream - is served from its run directory, so this is
/// a latency optimisation for the runs a dashboard is likely to be looking at,
/// not a correctness requirement.
const RETAINED_RUNS_IN_MEMORY: usize = 8;

/// Cycles an endurance run completes before the duration target may end it.
///
/// Two, because retention is a comparison and one measurement is not one. A
/// single-cycle endurance run would report the same numbers as a standard run
/// while claiming to have measured what happens over an hour, which is worse
/// than not running it: it would answer the question wrongly rather than
/// declining to answer.
pub(crate) const MIN_ENDURANCE_CYCLES: u32 = 2;

/// Reserve the entire storage pass before starting another endurance cycle.
/// Only an accounted, completed fixture can return unused allowance. Failed
/// passes and missing or inconsistent counters use their whole reservation.
struct StorageBudget {
    remaining: u64,
    per_pass: u64,
}

impl StorageBudget {
    fn reserve(&mut self) -> bool {
        let Some(remaining) = self.remaining.checked_sub(self.per_pass) else {
            return false;
        };
        self.remaining = remaining;
        true
    }

    fn settle(&mut self, declared_limit: Option<u64>, written: Option<u64>) {
        if declared_limit == Some(self.per_pass) {
            if let Some(bytes) = written.filter(|n| *n > 0 && *n <= self.per_pass) {
                self.remaining += self.per_pass - bytes;
            }
        }
    }
}

/// Absolute fallback for sustained high readings even if a sensor has no
/// critical limit. A valid sensor-specific limit applies immediately.
pub(crate) const THERMAL_ABORT_C: f64 = 100.0;

/// Consecutive seconds at [`THERMAL_ABORT_C`] before the run is stopped.
///
/// A single reading is not a condition. Sensors glitch, and a one-second spike
/// during a workload transition is normal on a machine that is otherwise fine.
const THERMAL_ABORT_SAMPLES: u32 = 30;

/// Longest any run may occupy the machine, whatever it was asked for.
///
/// A backstop behind the cycle target rather than a duplicate of it: the target
/// bounds when a *new cycle* may start, and this bounds the run. They differ
/// when something inside a cycle stops making progress, which is the case a
/// watchdog exists for.
fn hard_runtime_ceiling(handle: &RunHandle) -> Duration {
    // A generous multiple of what was asked for, because overshooting a cycle
    // boundary is ordinary and being killed for it would be a bug, not a guard.
    // The absolute ceiling still applies on top.
    let requested = handle.cycle_target.unwrap_or(Duration::from_secs(3600));
    (requested * 2).min(Duration::from_secs(
        u64::from(ENDURANCE_MAX_MINUTES) * 60 + 3600,
    ))
}

/// Residual CPU as a percentage of the whole machine. Process accounting
/// includes reaped children and the live interpreter under supervision.
/// Other children and kernel work can contribute to the residual.
const EXTERNAL_LOAD_WARN_PCT: f64 = 10.0;
/// Count consecutive valid observations. A missed tick has no vote.
const EXTERNAL_LOAD_WARN_SAMPLES: u32 = 20;
const EXTERNAL_LOAD_ABORT_PCT: f64 = 40.0;
const EXTERNAL_LOAD_ABORT_SAMPLES: u32 = 300;
/// What the watchdog decided about the latest telemetry sample.
enum WatchdogVerdict {
    /// Stop the run. The warning explains why, and reaches the bundle.
    Abort(Warning),
    /// Keep measuring, but the module in flight cannot be reported as clean.
    Degrade(Warning),
}

fn allocation_warning(change: &str) -> Warning {
    Warning {
        code: WarningCode::ValidationFailed,
        message: format!("CPU allocation check failed because {change}. Comparisons require a stable CPU allocation."),
        metric_key: None,
    }
}

/// A changed period or burst allowance can affect short tasks even at
/// identical nominal capacity.
fn quota_change(
    initial: &CpuAllocation,
    quota: CpuQuota,
    budgets: &[CpuBudget],
) -> Option<Warning> {
    let change = if initial.quota == CpuQuota::Unresolved || quota == CpuQuota::Unresolved {
        "the CPU quota could not be established".into()
    } else if initial.quota != quota {
        let value = |quota| match quota {
            CpuQuota::NoVisibleLimit => "no visible limit".into(),
            CpuQuota::Limited(v) => format!("{v} CPUs"),
            CpuQuota::Unresolved => "unknown".into(),
        };
        format!(
            "the visible CPU quota changed from {} to {}",
            value(initial.quota),
            value(quota)
        )
    } else if initial.budgets != budgets {
        "a visible CPU quota, period or burst allowance changed".into()
    } else {
        return None;
    };
    Some(allocation_warning(&change))
}

/// Even a same-sized replacement affinity mask can move work to a different socket.
fn allocation_change(initial: &CpuAllocation, live: &CpuAllocation) -> Option<Warning> {
    quota_change(initial, live.quota, &live.budgets).or_else(|| {
        if initial.affinity.is_none() || live.affinity.is_none() {
            Some(allocation_warning(
                "the CPU affinity could not be established",
            ))
        } else if initial.affinity != live.affinity {
            Some(allocation_warning("the observed CPU affinity changed"))
        } else {
            None
        }
    })
}

/// A read spans several files. Keep the identity of the specific attempt
/// that was active at its start, even if the next cycle repeats the ID.
struct TelemetryScope {
    epoch: u64,
    attempt: Option<Arc<ModuleId>>,
}

impl TelemetryScope {
    fn matching<'a>(&self, current: &'a Option<Arc<ModuleId>>) -> Option<&'a ModuleId> {
        let start = self.attempt.as_ref()?;
        current
            .as_ref()
            .filter(|now| Arc::ptr_eq(start, now))
            .map(Arc::as_ref)
    }
}

/// Run-scoped watchdog state.
///
/// Held by the telemetry task, which is the only thing already awake once a
/// second holding a live view of the machine.
struct Watchdog {
    /// State when the preceding CPU counter was read. A change disqualifies
    /// a delta even if a whole container workload fit between polls.
    load_epoch: u64,
    consecutive_hot: u32,
    consecutive_contended: u32,
    consecutive_heavily_contended: u32,
    /// True while the current contended stretch has already been announced, so
    /// an hour of competition produces one event rather than 3600. Cleared when
    /// the machine goes quiet again, so a second stretch is announced too.
    contention_reported: bool,
    load_guard: LoadGuard,
}

impl Watchdog {
    fn new(load_guard: LoadGuard) -> Self {
        Self {
            load_epoch: 0,
            consecutive_hot: 0,
            consecutive_contended: 0,
            consecutive_heavily_contended: 0,
            contention_reported: false,
            load_guard,
        }
    }

    #[cfg(test)]
    fn for_scope(scope: Scope) -> Self {
        Self::new(LoadGuard::classify(
            scope,
            CpuQuota::NoVisibleLimit,
            Some(8),
            Some(8),
            8,
        ))
    }

    fn disclosures(&self) -> Vec<String> {
        if self.load_guard == LoadGuard::Unavailable {
            self.load_guard
                .disclosure()
                .map(str::to_owned)
                .into_iter()
                .collect()
        } else {
            Vec::new()
        }
    }
    /// Apply a sample to both the safety checks and the signed record.
    /// A normal baseline has no rates. Keep one that causes a stop or
    /// contributes to the consecutive absolute temperature limit.
    fn observe(
        &mut self,
        handle: &RunHandle,
        snapshot: TelemetrySnapshot,
        scope: Option<TelemetryScope>,
        allocation_changed: Option<Warning>,
    ) -> bool {
        // Match a contention observation to the same module through the
        // warning and event writes. No system reads happen under this lock.
        let current = handle
            .current_module
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = scope.as_ref().and_then(|s| s.matching(&current));
        let epoch = scope.as_ref().map_or(0, |s| s.epoch);
        let verdict =
            match self.check_sample(handle, &snapshot, epoch, active.is_some(), scope.is_none()) {
                abort @ Some(WatchdogVerdict::Abort(_)) => abort,
                other => allocation_changed.map(WatchdogVerdict::Abort).or(other),
            };
        if scope.is_some() || verdict.is_some() || self.consecutive_hot > 0 {
            handle.record_telemetry(active.cloned(), snapshot);
        }
        let (warning, proceed) = match verdict {
            Some(WatchdogVerdict::Abort(warning)) => {
                handle.stop_with_reason(&warning.message);
                (warning, false)
            }
            Some(WatchdogVerdict::Degrade(warning)) => (warning, true),
            None => return true,
        };
        if let Some(module) = active.cloned() {
            handle.emit(Event::ModuleWarning(ModuleWarningEvent { module, warning }));
        }
        proceed
    }

    #[cfg(test)]
    fn check(
        &mut self,
        handle: &RunHandle,
        snapshot: &TelemetrySnapshot,
    ) -> Option<WatchdogVerdict> {
        self.check_sample(handle, snapshot, handle.load_epoch(), true, false)
    }

    /// Always check the hard runtime and thermal limits first, including
    /// intervals where attribution of residual CPU is impossible.
    fn check_sample(
        &mut self,
        handle: &RunHandle,
        snapshot: &TelemetrySnapshot,
        epoch_before_read: u64,
        attributable: bool,
        starting: bool,
    ) -> Option<WatchdogVerdict> {
        let elapsed = handle.started.elapsed();
        let ceiling = hard_runtime_ceiling(handle);
        if elapsed > ceiling {
            return Some(WatchdogVerdict::Abort(Warning {
                code: WarningCode::ValidationFailed,
                message: format!(
                    "The run reached its {} second time limit. The watchdog stopped it at \
                     {} seconds and kept the measurements collected so far.",
                    ceiling.as_secs(),
                    elapsed.as_secs(),
                ),
                metric_key: None,
            }));
        }

        if snapshot.cpu_core_coverage.is_some_and(|coverage| {
            coverage.must_stop(
                snapshot.cpu_temp_c,
                snapshot.cpu_critical_margin_c,
                snapshot.cpu_critical_margin_partial,
                starting,
            )
        }) {
            return Some(WatchdogVerdict::Abort(Warning {
                code: WarningCode::ThermalThrottle,
                message: "Core-only thermal observation lost coverage or reached a safety limit."
                    .into(),
                metric_key: None,
            }));
        }
        if let Some(margin) = snapshot.cpu_critical_margin_c.filter(|value| *value <= 0.0) {
            return Some(WatchdogVerdict::Abort(Warning {
                code: WarningCode::ThermalThrottle,
                message: format!(
                    "The watchdog stopped the run at the critical limit reported by a CPU sensor. Minimum remaining thermal margin {margin:.2} °C."
                ),
                metric_key: None,
            }));
        }
        match snapshot.cpu_temp_c {
            Some(temp) if temp >= THERMAL_ABORT_C => {
                self.consecutive_hot += 1;
                if self.consecutive_hot >= THERMAL_ABORT_SAMPLES {
                    return Some(WatchdogVerdict::Abort(Warning {
                        code: WarningCode::ThermalThrottle,
                        message: format!(
                            "The watchdog stopped the run after {THERMAL_ABORT_SAMPLES} consecutive readings at or \
                             above the absolute CPU temperature limit of {THERMAL_ABORT_C:.0} °C. \
                             Latest reading {temp:.1} °C."
                        ),
                        metric_key: None,
                    }));
                }
            }
            // The tally is of *consecutive* samples, so anything cooler resets it.
            _ => self.consecutive_hot = 0,
        }

        self.check_external_load(handle, snapshot, epoch_before_read, attributable)
    }

    /// Record each affected module, and announce the threshold crossing once.
    fn check_external_load(
        &mut self,
        handle: &RunHandle,
        snapshot: &TelemetrySnapshot,
        epoch_before_read: u64,
        attributable: bool,
    ) -> Option<WatchdogVerdict> {
        if self.load_guard == LoadGuard::Unavailable {
            return None;
        }
        let epoch = handle.load_epoch();
        let crossed = self.load_epoch != epoch || epoch_before_read != epoch;
        // A failed /proc/stat read can extend the next delta back across
        // this tick. Keep the prior epoch until we have a new endpoint.
        // If the scope changed during sampling, the next delta can still
        // contain work done under suspension, hence the pre-read epoch.
        if !snapshot.cpu_unavailable {
            self.load_epoch = epoch_before_read;
        }
        if crossed || epoch % 2 == 1 {
            self.consecutive_contended = 0;
            self.consecutive_heavily_contended = 0;
            self.contention_reported = false;
            return None;
        }
        // A tick whose `/proc/stat` read failed carries placeholder zeroes, not a
        // quiet machine. Falling through would clear both tallies, so a host
        // dropping every other sample could sit above the ceiling indefinitely
        // and never reach the consecutive count that fires. Hold the counters
        // instead: a missing observation is neither evidence of contention nor
        // evidence of its absence, and this is a guard that stops runs.
        if snapshot.cpu_unavailable || snapshot.cpu_external_unavailable {
            return None;
        }
        let external = snapshot.cpu_external_busy_pct;

        if external >= EXTERNAL_LOAD_ABORT_PCT {
            self.consecutive_heavily_contended += 1;
        } else {
            self.consecutive_heavily_contended = 0;
        }
        if self.consecutive_heavily_contended >= EXTERNAL_LOAD_ABORT_SAMPLES {
            let warning = Warning {
                code: WarningCode::ExternalLoad,
                message: format!(
                    "The watchdog stopped the run at the load ceiling. Residual CPU was at least \
                     {EXTERNAL_LOAD_ABORT_PCT:.0}% of machine capacity for {EXTERNAL_LOAD_ABORT_SAMPLES} consecutive valid observations. \
                     The latest estimate was {external:.0}%. Kernel work or child processes can contribute."
                ),
                metric_key: None,
            };
            // The threshold can be reached on the first tick of a new
            // module. Preserve the abort on that attempt even if all
            // preceding warnings belonged to a different module.
            if attributable {
                handle.note_contention(&warning);
            }
            return Some(WatchdogVerdict::Abort(warning));
        }

        if external >= EXTERNAL_LOAD_WARN_PCT {
            self.consecutive_contended += 1;
        } else {
            self.consecutive_contended = 0;
            self.contention_reported = false;
            return None;
        }
        if self.consecutive_contended < EXTERNAL_LOAD_WARN_SAMPLES || !attributable {
            return None;
        }

        let warning = Warning {
            code: WarningCode::ExternalLoad,
            message: format!(
                "Residual CPU reached at least {EXTERNAL_LOAD_WARN_PCT:.0}% of machine capacity \
                 for {EXTERNAL_LOAD_WARN_SAMPLES} consecutive valid observations across the run. \
                 The latest estimate was {external:.0}%. Kernel work or child processes can contribute."
            ),
            metric_key: None,
        };
        handle.note_contention(&warning);
        if self.contention_reported {
            return None;
        }
        self.contention_reported = true;
        Some(WatchdogVerdict::Degrade(warning))
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RunError {
    #[error("a run is already in progress: {0}")]
    AlreadyRunning(RunId),
    #[error("the agent is shutting down")]
    ShuttingDown,
    #[error("the agent state is busy: {0}")]
    Busy(String),
    #[error("no modules resolved for profile `{0}`")]
    NoModules(Profile),
    #[error("unknown module(s): {0}")]
    UnknownModules(String),
    #[error("{message}")]
    InvalidPlan { code: &'static str, message: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Internal(String),
}

/// A named preset expands before any event or signed record is produced.
/// Existing v1 readers see a Custom result with an explicit module set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanProfile {
    Builtin(Profile),
    StandardLocal,
}

impl std::str::FromStr for PlanProfile {
    type Err = darcbench_protocol::ProtocolError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw.eq_ignore_ascii_case("standard-local") || raw.eq_ignore_ascii_case("standard_local")
        {
            Ok(Self::StandardLocal)
        } else {
            raw.parse().map(Self::Builtin)
        }
    }
}

pub(crate) const STANDARD_LOCAL_MODULES: [&str; 4] = [
    "cpu.mixed",
    "memory.bandwidth",
    "storage.mixed",
    "web.static",
];

/// Resolve the requested workload once, before acquiring a run slot. Both the
/// preview and the execution path use this type. The publication profile can be
/// Custom without losing the workload's repetition policy or duration.
#[derive(Debug)]
pub(crate) struct RunPlan {
    require_all: bool,
    profile: Profile,
    workload: Profile,
    modules: Vec<ModuleId>,
    cycle_target: Option<Duration>,
}

impl RunPlan {
    pub(crate) fn from_cli(args: crate::cli::PlanArgs) -> Result<Self, RunError> {
        if let Some(expected) = args.expect_agent_sha256 {
            // Check the executing image, even if the path used for a preceding
            // doctor invocation now refers to another build. This is distinct
            // from the preflight findings that --force can acknowledge.
            let actual = BundleMeta::new(AGENT_VERSION).agent_build_hash;
            if actual.as_deref() != Some(&expected) {
                return Err(RunError::InvalidPlan {
                    code: "agent.executable",
                    message: if actual.is_some() {
                        "agent SHA-256 differs from --expect-agent-sha256".into()
                    } else {
                        "cannot read the agent executable to check --expect-agent-sha256".into()
                    },
                });
            }
        }
        let mut plan = Self::from_selection(
            &Registry::builtin(),
            args.profile,
            args.modules,
            args.duration_minutes,
        )?;
        plan.require_all = args.require_all;
        Ok(plan)
    }

    pub(crate) fn require_all(&self) -> bool {
        self.require_all
    }

    pub(crate) fn from_selection(
        registry: &Registry,
        choice: PlanProfile,
        modules: Option<Vec<ModuleId>>,
        duration_minutes: Option<u32>,
    ) -> Result<Self, RunError> {
        match choice {
            PlanProfile::Builtin(profile) => {
                Self::resolve(registry, profile, modules, duration_minutes)
            }
            PlanProfile::StandardLocal => {
                if modules.is_some() {
                    return Err(RunError::InvalidPlan {
                        code: "fixed_preset",
                        message: "The standard-local preset uses a fixed set of local modules."
                            .into(),
                    });
                }
                let ids = STANDARD_LOCAL_MODULES
                    .iter()
                    .map(|id| ModuleId::new(id))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| RunError::Internal(error.to_string()))?;
                if ids.iter().any(|id| {
                    registry
                        .get(id)
                        .is_none_or(|module| module.manifest().max_network_bytes != 0)
                }) {
                    return Err(RunError::InvalidPlan {
                        code: "local_preset_unavailable",
                        message: "The local preset requires four available modules with zero external transfers.".into(),
                    });
                }
                Self::resolve(registry, Profile::Standard, Some(ids), duration_minutes)
            }
        }
    }

    pub(crate) fn modules(&self) -> &[ModuleId] {
        &self.modules
    }

    pub(crate) fn workload(&self) -> Profile {
        self.workload
    }

    pub(crate) fn profile(&self) -> Profile {
        self.profile
    }

    fn parameters(
        &self,
        registry: &Registry,
        state_dir: Option<&std::path::Path>,
        inventory: &Inventory,
    ) -> ModuleParams {
        let scratch = state_dir.and_then(|root| StatePath::join(root, &["scratch"]).ok());
        let facts = machine_facts(inventory, scratch.as_ref());
        // Freeze the worker count for preflight, allocation and every pass.
        let mut params = ModuleParams::for_profile(self.workload).with_facts(facts);
        params.threads = inventory.cpu.logical_cpus.max(1);
        if self
            .modules
            .iter()
            .any(|id| id.as_str() == darcbench_modules::storage_mixed::MODULE_ID)
        {
            params.scratch_disks = inventory
                .storage
                .devices
                .iter()
                .map(|d| (d.name.clone(), d.size_bytes))
                .collect();
        }
        if self
            .modules
            .iter()
            .any(|id| id.as_str() == darcbench_modules::memory_bandwidth::MODULE_ID)
        {
            // When memory is the binding constraint, avoid planning right at
            // the refusal boundary. Allow for agent growth and preceding
            // modules. Freeze the working sets once, including for Endurance.
            let evidence =
                crate::evidence_cost::EvidencePlan::new(&self.modules, registry, &params)
                    .for_run(self.cycle_target)
                    .memory;
            params.facts.evidence_reserve_bytes = evidence;
            params.facts.available_bytes = params
                .facts
                .available_bytes
                .map(|available| memory_planning_bytes(available, evidence));
        }
        match scratch {
            Some(dir) => params.with_scratch_dir(dir.as_path().to_path_buf()),
            None => params,
        }
    }

    fn preflight(
        &self,
        registry: &Registry,
        state_dir: Option<&std::path::Path>,
        inventory: &Inventory,
        params: &ModuleParams,
        force: bool,
        thermals: darcbench_inventory::telemetry::CpuThermals,
    ) -> darcbench_protocol::events::PreflightCompleted {
        crate::preflight::run(&crate::preflight::PreflightInput {
            inventory,
            thermals,
            registry,
            modules: &self.modules,
            profile: self.profile,
            params,
            state_dir,
            force,
            require_all: self.require_all,
            cycle_target: self.cycle_target,
        })
    }

    pub(crate) fn preview(
        &self,
        registry: &Registry,
        state_dir: &std::path::Path,
        inventory: &Inventory,
        thermals: darcbench_inventory::telemetry::CpuThermals,
    ) -> darcbench_protocol::events::PreflightCompleted {
        self.preview_with_params(registry, state_dir, inventory, thermals)
            .0
    }

    /// Keep the exact resource plan behind the preflight response for doctor.
    pub(crate) fn preview_with_params(
        &self,
        registry: &Registry,
        state_dir: &std::path::Path,
        inventory: &Inventory,
        thermals: darcbench_inventory::telemetry::CpuThermals,
    ) -> (darcbench_protocol::events::PreflightCompleted, ModuleParams) {
        let state_dir = crate::config::planned_state_dir(state_dir).ok();
        let params = self.parameters(registry, state_dir, inventory);
        let mut result = self.preflight(registry, state_dir, inventory, &params, false, thermals);
        if self.require_all && result.passed {
            let checks = darcbench_modules::prerequisites::check(&self.modules, || false);
            crate::preflight::record_probes(&mut result, &self.modules, &checks);
        }
        (result, params)
    }
    pub(crate) fn resolve(
        registry: &Registry,
        workload: Profile,
        requested: Option<Vec<ModuleId>>,
        duration_minutes: Option<u32>,
    ) -> Result<Self, RunError> {
        let default_minutes = workload.cycle_target_minutes();
        if let Some(minutes) = duration_minutes {
            if default_minutes.is_none() {
                return Err(RunError::InvalidPlan {
                    code: "duration_not_supported",
                    message: format!(
                        "Only a cycling profile supports a duration. `{workload}` runs once."
                    ),
                });
            }
            if !(ENDURANCE_MIN_MINUTES..=ENDURANCE_MAX_MINUTES).contains(&minutes) {
                return Err(RunError::InvalidPlan {
                    code: "invalid_duration",
                    message: format!("The duration must be between {ENDURANCE_MIN_MINUTES} and {ENDURANCE_MAX_MINUTES} minutes."),
                });
            }
        }

        if workload == Profile::Custom && requested.is_none() {
            return Err(RunError::InvalidPlan {
                code: "custom_modules_required",
                message: "A custom run requires an explicit list of modules.".into(),
            });
        }
        let custom = requested.is_some() || duration_minutes.is_some();
        let allowed = registry.modules_for_profile(workload);
        let modules = requested.unwrap_or_else(|| allowed.clone());
        if modules.is_empty() {
            return Err(RunError::NoModules(workload));
        }
        registry.validate(&modules).map_err(|unknown| {
            RunError::UnknownModules(
                unknown
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        })?;
        // A transfer budget applies to the whole run. Never instantiate a
        // module twice, even in a one-shot plan, or cycle an unapproved one.
        let mut seen = std::collections::HashSet::new();
        for id in &modules {
            if workload == Profile::ReadOnly && !allowed.contains(id) {
                return Err(RunError::InvalidPlan {
                    code: "module_not_read_only",
                    message: format!("Module `{id}` is outside the read-only workload."),
                });
            }
            if !seen.insert(id) {
                return Err(RunError::InvalidPlan {
                    code: "duplicate_module",
                    message: format!("Module `{id}` was requested more than once."),
                });
            }
            if default_minutes.is_some()
                && (!allowed.contains(id)
                    || registry
                        .get(id)
                        .is_some_and(|m| m.manifest().max_network_bytes != 0))
            {
                return Err(RunError::InvalidPlan {
                    code: "module_not_cycle_safe",
                    message: format!("Module `{id}` cannot be repeated by `{workload}`."),
                });
            }
        }

        Ok(Self {
            require_all: false,
            profile: if custom { Profile::Custom } else { workload },
            workload,
            modules,
            cycle_target: duration_minutes
                .or(default_minutes)
                .map(|m| Duration::from_secs(u64::from(m) * 60)),
        })
    }
}

/// At most one of each kind per attempt. An allocation change and
/// residual load can coincide, and each has a different interpretation.
#[derive(Default)]
struct AttemptWarnings {
    contention: Option<Warning>,
    allocation: Option<Warning>,
}

/// Only the standalone JSON command has no live clients. Choose before
/// dispatch, since an empty subscriber list cannot rule out a late viewer.
#[derive(Clone, Copy)]
pub(crate) enum EventDelivery {
    Live,
    LogOnly,
}

struct LiveEvents {
    replay: VecDeque<Envelope>,
    /// Closed by the terminal event, leaving the replay window available.
    sender: Option<broadcast::Sender<Envelope>>,
}

/// Live state of one run.
pub(crate) struct RunHandle {
    pub(crate) id: RunId,
    pub(crate) profile: Profile,
    pub(crate) modules: Vec<ModuleRef>,
    pub(crate) created_at: darcbench_protocol::Timestamp,
    /// How long to keep repeating the module set, for a profile that cycles.
    ///
    /// `None` is one pass and stop, which is every profile but `endurance`.
    pub(crate) cycle_target: Option<Duration>,
    started: Instant,
    seq: AtomicU64,
    /// Lifecycle state, published through a `watch` channel so a waiter is
    /// woken the moment the run finishes instead of discovering it on the next
    /// poll. `state_rx` exists only to make the synchronous `state()` read
    /// cheap from the blocking module threads.
    state: watch::Sender<RunState>,
    state_rx: watch::Receiver<RunState>,
    /// This lock orders all emissions, including runs without a replay window.
    events: RwLock<Option<LiveEvents>>,
    /// The full stream until publication, including failed saves.
    record: Mutex<EventRecord>,
    /// Set only when the bundle has reached its final path. A later prune
    /// and a write that failed before publication have different semantics.
    published: std::sync::OnceLock<std::fs::Metadata>,
    /// A sync error after publication cannot change a signed outcome.
    durability_unconfirmed: AtomicBool,
    /// Workers poll this one-way flag inside measured loops. There are no
    /// async waiters or child tokens on a run. The separate server shutdown
    /// token still wakes async waiters.
    cancelled: AtomicBool,
    results: Mutex<crate::attempts::Attempts>,
    completed_in_cycle: AtomicU32,
    telemetry: Mutex<TelemetrySeries>,
    /// Published exactly once. Readers borrow the immutable result, including
    /// all retained samples, for the lifetime of this handle.
    bundle: OnceLock<Bundle>,
    current_module: RwLock<Option<Arc<ModuleId>>>,
    /// Why the watchdog stopped the run, if it did.
    stopped_because: RwLock<Option<String>>,
    /// The coordinator and the watchdog share this bounded record.
    attempt_warnings: Mutex<AttemptWarnings>,
    /// Guards that could not be armed on this host, recorded into the bundle.
    guards_not_enforced: RwLock<Vec<String>>,
    /// Odd while suspended, even while active. The sole writer is the
    /// module loop. Each change invalidates outstanding CPU deltas.
    load_epoch: AtomicU64,
    /// One interpreter at a time, local to this run. No PID enters an event.
    interpreter: darcbench_inventory::telemetry::InterpreterCpu,
}

impl std::fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunHandle")
            .field("id", &self.id)
            .field("profile", &self.profile)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl RunHandle {
    #[cfg(test)]
    fn new(
        id: RunId,
        profile: Profile,
        modules: Vec<ModuleRef>,
        cycle_target: Option<Duration>,
    ) -> Arc<Self> {
        Self::with_delivery(id, profile, modules, cycle_target, EventDelivery::Live)
    }

    fn with_delivery(
        id: RunId,
        profile: Profile,
        modules: Vec<ModuleRef>,
        cycle_target: Option<Duration>,
        delivery: EventDelivery,
    ) -> Arc<Self> {
        let live = match delivery {
            EventDelivery::Live => Some(LiveEvents {
                replay: VecDeque::new(),
                sender: Some(broadcast::channel(REPLAY_BUFFER).0),
            }),
            EventDelivery::LogOnly => None,
        };
        let (state, state_rx) = watch::channel(RunState::Created);
        Arc::new(Self {
            id,
            profile,
            modules,
            created_at: darcbench_protocol::Timestamp::now(),
            cycle_target,
            started: Instant::now(),
            seq: AtomicU64::new(0),
            state,
            state_rx,
            events: RwLock::new(live),
            record: Mutex::new(EventRecord::new()),
            published: std::sync::OnceLock::new(),
            durability_unconfirmed: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            results: Mutex::default(),
            completed_in_cycle: AtomicU32::new(0),
            telemetry: Mutex::default(),
            bundle: OnceLock::new(),
            current_module: RwLock::new(None),
            stopped_because: RwLock::new(None),
            attempt_warnings: Mutex::new(AttemptWarnings::default()),
            guards_not_enforced: RwLock::new(Vec::new()),
            load_epoch: AtomicU64::new(0),
            interpreter: Default::default(),
        })
    }

    fn set_load_ceiling_suspended(&self, suspended: bool) {
        if (self.load_epoch() % 2 == 1) != suspended {
            self.load_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn load_epoch(&self) -> u64 {
        self.load_epoch.load(Ordering::SeqCst)
    }

    fn telemetry_scope(&self) -> TelemetryScope {
        let current = self
            .current_module
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        TelemetryScope {
            epoch: self.load_epoch(),
            attempt: current.clone(),
        }
    }

    fn begin_module(&self, module: ModuleId, suspend: bool) {
        let mut current = self
            .current_module
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.take_attempt_warnings();
        self.set_load_ceiling_suspended(suspend);
        *current = Some(Arc::new(module));
    }

    fn finish_module(&self) -> Vec<Warning> {
        let mut current = self
            .current_module
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = None;
        self.set_load_ceiling_suspended(false);
        let warnings = self.take_attempt_warnings();
        warnings
            .contention
            .into_iter()
            .chain(warnings.allocation)
            .collect()
    }

    /// Guards this run did not apply, for the bundle.
    ///
    /// The host-level ones are decided before the first sample; the suspension
    /// below is decided per module, so it is added here rather than there. It
    /// is stated even though the affected modules completed normally: "the
    /// ceiling was not enforced" and "the ceiling was enforced and found
    /// nothing" are different claims, and only one of them is true.
    fn guards_not_enforced(&self) -> Vec<String> {
        let mut guards = self
            .guards_not_enforced
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        if self.interpreter.incomplete() {
            guards.push(
                "Live interpreter CPU accounting was incomplete. Residual CPU is unavailable across affected intervals.".to_string(),
            );
        }
        if self.load_epoch() > 0 {
            guards.push(
                "The runtime load ceiling was suspended for container workloads. CPU intervals \
                 overlapping those workloads cannot distinguish their cost from other activity."
                    .to_string(),
            );
        }
        guards
    }

    fn record_telemetry(&self, module: Option<ModuleId>, snapshot: TelemetrySnapshot) {
        self.telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(&snapshot);
        self.emit(Event::ModuleTelemetry(Box::new(TelemetryEvent {
            module,
            cpu_busy_pct: snapshot.cpu_busy_pct,
            cpu_external_busy_pct: snapshot.cpu_external_busy_pct,
            cpu_unavailable: snapshot.cpu_unavailable,
            cpu_external_unavailable: snapshot.cpu_external_unavailable,
            cpu_interval_ticks: snapshot.cpu_interval_ticks,
            cpu_time: snapshot.cpu_time,
            cgroup_cpu: snapshot.cgroup_cpu,
            cpu_steal_pct: snapshot.cpu_steal_pct,
            cpu_iowait_pct: snapshot.cpu_iowait_pct,
            procfs: snapshot.procfs,
            load1: snapshot.load1,
            agent_rss_bytes: snapshot.agent_rss_bytes,
            mem_used_bytes: snapshot.mem_used_bytes,
            mem_total_bytes: snapshot.mem_total_bytes,
            swap_used_bytes: snapshot.swap_used_bytes,
            cpu_freq_mhz: snapshot.cpu_freq_mhz,
            cpu_temp_c: snapshot.cpu_temp_c,
            cpu_critical_margin_c: snapshot.cpu_critical_margin_c,
            cpu_critical_margin_partial: snapshot.cpu_critical_margin_partial,
            cpu_core_coverage: snapshot.cpu_core_coverage,
            psi_cpu_some_avg10: snapshot.psi_cpu_some_avg10,
            psi_io_some_avg10: snapshot.psi_io_some_avg10,
            psi_mem_some_avg10: snapshot.psi_mem_some_avg10,
            disk_unavailable: snapshot.disk_unavailable,
            net_unavailable: snapshot.net_unavailable,
            disk_read_bytes_per_s: snapshot.disk_read_bytes_per_s,
            disk_write_bytes_per_s: snapshot.disk_write_bytes_per_s,
            net_rx_bytes_per_s: snapshot.net_rx_bytes_per_s,
            net_tx_bytes_per_s: snapshot.net_tx_bytes_per_s,
        })));
    }

    fn telemetry_count(&self) -> usize {
        self.telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn take_attempt_warnings(&self) -> AttemptWarnings {
        std::mem::take(
            &mut *self
                .attempt_warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn note_contention(&self, warning: &Warning) {
        // Keep the latest reading of a sustained episode.
        self.attempt_warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contention = Some(warning.clone());
    }

    /// A persistent change is observed by both the coordinator and the
    /// periodic sampler. Report it at first detection and keep it even if
    /// the original assignment is restored before the attempt returns.
    fn note_allocation(&self, module: &ModuleId, warning: Warning) {
        {
            let mut slot = self
                .attempt_warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.allocation.is_some() {
                return;
            }
            slot.allocation = Some(warning.clone());
        }
        self.emit(Event::ModuleWarning(ModuleWarningEvent {
            module: module.clone(),
            warning,
        }));
    }

    fn sampled_quota(&self, started: &TelemetryScope, warning: Warning) {
        // A read spanning an attempt boundary cannot locate a transient change.
        let current = self
            .current_module
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(id) = started.matching(&current) {
            self.note_allocation(id, warning);
        }
    }

    pub(crate) fn state(&self) -> RunState {
        *self.state_rx.borrow()
    }

    fn set_state(&self, state: RunState) {
        // A send error means every receiver has been dropped, which cannot
        // happen while `state_rx` is held by this handle.
        let _ = self.state.send(state);
    }

    /// Resolves once the run reaches a terminal state.
    ///
    /// Edge cases are handled by `watch`'s own semantics: the initial `borrow`
    /// covers a run that is *already* terminal, and `changed()` only observes
    /// transitions after this receiver was created, so no wake-up can be
    /// missed between the two.
    pub(crate) async fn wait_for_terminal(&self) {
        let mut rx = self.state.subscribe();
        loop {
            if rx.borrow_and_update().is_terminal() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn cancel(&self) {
        // Publish the preceding stop reason to observers of this request.
        self.cancelled.store(true, Ordering::Release);
    }

    fn stop_with_reason(&self, reason: &str) {
        if let Ok(mut stopped) = self.stopped_because.write() {
            stopped.get_or_insert_with(|| reason.to_owned());
        }
        self.cancel();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Envelope> {
        self.events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|live| live.sender.as_ref())
            .map_or_else(|| broadcast::channel(1).1, broadcast::Sender::subscribe)
    }

    /// Events with `seq > after`, for replay after a reconnect.
    ///
    /// Returns `None` if replay was disabled or the requested position fell
    /// out of the buffer. A client must be able to distinguish gaps from EOF.
    pub(crate) fn events_since(&self, after: Option<u64>) -> Option<Vec<Envelope>> {
        let live = self.events.read().ok()?;
        let events = &live.as_ref()?.replay;
        match after {
            None => Some(events.iter().cloned().collect()),
            Some(after) => {
                // The next sequence number this client still needs. Saturating
                // because `Last-Event-ID` is caller-supplied: `u64::MAX + 1`
                // would panic a debug build and wrap to 0 in a release one.
                let needed = after.saturating_add(1);
                let first_available = events.front().map(|e| e.seq);
                if first_available.is_some_and(|first| needed < first) {
                    return None;
                }
                // The buffer is ordered by `seq` (see `emit`), so the resume
                // point is a binary search rather than a scan of all 4096.
                let start = events.partition_point(|e| e.seq <= after);
                Some(events.iter().skip(start).cloned().collect())
            }
        }
    }

    pub(crate) fn bundle(&self) -> Option<&Bundle> {
        self.bundle.get()
    }

    pub(crate) fn durability_unconfirmed(&self) -> bool {
        self.durability_unconfirmed.load(Ordering::Acquire)
    }

    pub(crate) fn summary(&self) -> RunSummary {
        // Results move into the signed bundle at finalisation. Keep live
        // progress stable during that handoff without scanning earlier cycles.
        let progress = completion_share(
            self.completed_in_cycle.load(Ordering::Relaxed) as usize,
            self.modules.len(),
        );
        let (finished_at, total_score, result_state) = self
            .bundle()
            .map(|b| {
                (
                    Some(b.run.finished_at),
                    b.scores.total,
                    Some(b.verdict.state),
                )
            })
            .unwrap_or_default();
        RunSummary {
            run_id: self.id.clone(),
            profile: self.profile,
            state: self.state(),
            created_at: self.created_at,
            finished_at,
            modules: self.modules.iter().map(|m| m.id.clone()).collect(),
            progress,
            total_score,
            result_state,
            durability_unconfirmed: self.durability_unconfirmed(),
        }
    }

    /// Emits an event, assigning the next sequence number.
    ///
    /// Sequence allocation, the replay-buffer append and the broadcast all
    /// happen under one lock. Allocating `seq` outside it would let the two
    /// concurrent emitters - the blocking module thread and the 1 Hz telemetry
    /// task - interleave between `fetch_add` and the append, so the replay
    /// buffer, `events.ndjson` and the live SSE stream could each carry a lower
    /// sequence number after a higher one. Clients fold the stream by `seq` and
    /// discard anything not newer than what they have already seen, so an
    /// out-of-order delivery is a silently dropped event, not a cosmetic
    /// problem.
    fn emit(&self, event: Event) {
        // Recover rather than discard on poisoning: losing the event stream is
        // worse than proceeding, and nothing under this lock can panic.
        let mut events = self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let envelope = self.envelope(self.seq.load(Ordering::Relaxed), event);
        self.record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append(&envelope);
        self.dispatch(&mut events, envelope);
    }

    fn envelope(&self, seq: u64, event: Event) -> Envelope {
        Envelope {
            protocol: PROTOCOL_VERSION.to_string(),
            run_id: self.id.clone(),
            seq,
            ts: darcbench_protocol::Timestamp::now(),
            mono_ms: self.started.elapsed().as_millis() as u64,
            event,
        }
    }

    /// Called under the emission lock after the envelope has been recorded.
    /// A successful commit already wrote its two terminal events to disk.
    fn dispatch(&self, events: &mut Option<LiveEvents>, envelope: Envelope) {
        self.seq.store(envelope.seq + 1, Ordering::Relaxed);
        let Some(live) = events else {
            return;
        };
        if live.replay.len() >= REPLAY_BUFFER {
            live.replay.pop_front();
        }
        // A new subscriber cannot join between the count and queue insertion.
        let terminal = envelope.event.is_stream_terminal();
        if let Some(tx) = live.sender.as_ref().filter(|tx| tx.receiver_count() > 0) {
            live.replay.push_back(envelope.clone());
            let _ = tx.send(envelope);
        } else {
            live.replay.push_back(envelope);
        }
        if terminal {
            live.sender = None;
        }
    }

    pub(crate) fn last_seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst).saturating_sub(1)
    }
}

/// Bridges a running module to the event stream.
struct RunReporter {
    handle: Arc<RunHandle>,
    module: ModuleId,
}

impl ModuleReporter for RunReporter {
    fn interpreter_event(&self, event: InterpreterEvent) {
        if matches!(self.module.as_str(), "php.runtime" | "node.runtime") {
            let interpreter = &self.handle.interpreter;
            match event {
                InterpreterEvent::Started(pid) => interpreter.started(pid),
                InterpreterEvent::Reaping => interpreter.reaping(),
                InterpreterEvent::Finished => interpreter.finished(),
                InterpreterEvent::Unconfirmed => interpreter.unconfirmed(),
            }
        }
    }

    fn sample(
        &self,
        metric_key: &str,
        unit: &str,
        rep: u32,
        warmup: bool,
        value: f64,
        duration_ms: f64,
        module_progress: f64,
    ) {
        self.handle.emit(Event::ModuleSample(ModuleSampleEvent {
            module: self.module.clone(),
            metric_key: metric_key.to_string(),
            rep,
            warmup,
            value,
            unit: unit.to_string(),
            duration_ms,
            module_progress,
        }));
    }

    fn warn(&self, warning: Warning) {
        self.handle.emit(Event::ModuleWarning(ModuleWarningEvent {
            module: self.module.clone(),
            warning,
        }));
    }

    fn request_stop(&self, reason: &str) {
        self.handle.stop_with_reason(reason);
    }

    fn check_memory(&self, peak_bytes: u64) -> Result<(), ModuleError> {
        if peak_bytes == 0 {
            return Ok(());
        }
        self.check_live_memory(
            peak_bytes,
            darcbench_inventory::platform::available_memory_now(),
        )
    }

    fn is_cancelled(&self) -> bool {
        self.handle.is_cancelled()
    }
}

/// Admission and the active handle must change under the same lock.
#[derive(Default)]
struct RunRegistry {
    shutting_down: bool,
    handles: Vec<Arc<RunHandle>>,
}

impl RunRegistry {
    fn active(&self) -> Option<&Arc<RunHandle>> {
        self.handles.iter().find(|run| !run.state().is_terminal())
    }
}

/// The rename made this identity visible. Only failures *before* that
/// boundary can cause finalisation to sign an alternative failure record.
struct PublishedRun {
    tail: [Envelope; 2],
    sync_error: Option<std::io::Error>,
}

/// Owns every run this agent knows about.
pub(crate) struct RunManager {
    registry: Registry,
    model: ScoringModel,
    state_dir: std::path::PathBuf,
    key: Arc<AgentKey>,
    runs: RwLock<RunRegistry>,
    /// The run index. An index over the bundles, never a second copy of them -
    /// see [`crate::index`] and ADR-0005.
    index: RunIndex,
    #[cfg(test)]
    fail_runs_sync: AtomicBool,
    /// Replaces the storage allowance, so a test need not write gigabytes.
    #[cfg(test)]
    storage_budget: std::sync::Mutex<Option<StorageBudget>>,
}

impl std::fmt::Debug for RunManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunManager")
            .field("state_dir", &self.state_dir)
            .finish_non_exhaustive()
    }
}

impl RunManager {
    pub(crate) fn new(state_dir: std::path::PathBuf, key: Arc<AgentKey>) -> Self {
        // An index that cannot be opened is degraded, not fatal. The bundles
        // are the results; refusing to run a benchmark because a cache of their
        // metadata would not open gets the priority exactly backwards. The
        // in-memory fallback keeps this process's own runs listable.
        let index = RunIndex::open(state_dir.join(crate::index::INDEX_FILE))
            .or_else(|error| {
                tracing::warn!(
                    %error,
                    "the run index could not be opened; falling back to an in-memory index for \
                     this process. The bundles under `runs/` are unaffected."
                );
                RunIndex::in_memory()
            })
            .unwrap_or_else(|_| {
                // Two failures in a row means SQLite itself is unusable here.
                // Everything that reads the index treats an empty one as "no
                // history", which is exactly what this is.
                tracing::warn!("no run index is available; run history will be empty");
                RunIndex::unavailable()
            });
        Self {
            registry: Registry::builtin(),
            model: ScoringModel::current(),
            state_dir,
            key,
            runs: RwLock::new(RunRegistry::default()),
            index,
            #[cfg(test)]
            fail_runs_sync: AtomicBool::new(false),
            #[cfg(test)]
            storage_budget: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn index(&self) -> &RunIndex {
        &self.index
    }

    pub(crate) fn compare_saved(
        &self,
        baseline: &RunId,
        candidate: &RunId,
    ) -> Result<Option<crate::index::Comparison>, crate::index::IndexError> {
        RunIndex::compare_saved(&self.state_dir.join("runs"), baseline, candidate)
    }

    /// A separate CLI can prune a published run while this server is idle.
    /// Never revive a removed or replaced bundle from the replay cache.
    /// A run whose commit failed is still recoverable in memory.
    fn visible(&self, run: &RunHandle) -> bool {
        let Some(saved) = run.published.get() else {
            return true;
        };
        let Some(now) = self.bundle_metadata(&run.id) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (saved.dev(), saved.ino(), saved.ctime(), saved.ctime_nsec())
                != (now.dev(), now.ino(), now.ctime(), now.ctime_nsec())
            {
                return false;
            }
        }
        saved.len() == now.len() && saved.modified().ok() == now.modified().ok()
    }

    pub(crate) fn bundle_metadata(&self, id: &RunId) -> Option<std::fs::Metadata> {
        let root = self.state_dir.join("runs");
        crate::config::validate_directory(&root, true).ok()?;
        let dir = root.join(id.as_str());
        crate::config::validate_directory(&dir, true).ok()?;
        crate::config::regular_file_metadata(&dir.join("bundle.json")).ok()
    }

    /// Drop stale handles first, then keep a bounded set for fast replay.
    /// Active work and unpublished failures still depend on the registry.
    fn evict_replayable(&self, runs: &mut Vec<Arc<RunHandle>>) {
        runs.retain(|run| !run.state().is_terminal() || self.visible(run));
        let replayable =
            |run: &Arc<RunHandle>| run.state().is_terminal() && run.published.get().is_some();
        let mut evictable = runs.iter().filter(|r| replayable(r)).count();
        if evictable <= RETAINED_RUNS_IN_MEMORY {
            return;
        }
        // `retain` visits in insertion order, so the oldest go first.
        runs.retain(|run| {
            if evictable > RETAINED_RUNS_IN_MEMORY && replayable(run) {
                evictable -= 1;
                false
            } else {
                true
            }
        });
    }

    /// Where a run's artifacts were written.
    pub(crate) fn run_dir(&self, id: &RunId) -> std::path::PathBuf {
        self.state_dir.join("runs").join(id.as_str())
    }

    /// The bundle on disk for a run this process did not execute.
    ///
    /// `get` searches `runs`, which only ever holds runs *this* process started.
    /// Every per-run endpoint resolved through it alone, so a `serve` started
    /// after a CLI run listed the run from the index and then answered 404 for
    /// its bundle, its report and its event stream - with the files sitting in
    /// the run directory the whole time. That is the same defect the index was
    /// introduced to fix for the *list*, left half-migrated.
    ///
    /// Reading the bundle back is what `reconcile` already does at startup, and
    /// it is the hierarchy ADR-0005 sets: the bundles are the source of truth,
    /// the index is a cache over them, and memory is a cache over that.
    pub(crate) fn stored_bundle(&self, id: &RunId) -> Option<Bundle> {
        crate::artifacts::read_signed_bundle(&self.state_dir.join("runs"), id).ok()
    }

    /// A reconnect needs only the unseen events. A gap or corruption anywhere
    /// in the recorded log still makes the entire replay unavailable.
    pub(crate) fn stored_events(&self, id: &RunId, after: Option<u64>) -> Option<Vec<Envelope>> {
        let runs = self.state_dir.join("runs");
        let bundle = crate::artifacts::read_bundle(&runs, id).ok()?;
        let file = crate::artifacts::open_file(&runs, id, "events.ndjson").ok()?;
        let reader = std::io::BufReader::new(file);
        match darcbench_report::event_log::verify_replay(&bundle, reader, after) {
            Ok(log) => Some(log.events),
            Err(error) => {
                tracing::warn!(%id, %error, "stored event log rejected");
                None
            }
        }
    }

    /// Brings the index back into agreement with the bundles on disk.
    ///
    /// Called once at startup. This is what makes a lost or corrupted index a
    /// rebuild rather than lost history, and what stops a list full of runs an
    /// operator deleted by hand.
    pub(crate) fn reconcile_index(&self) {
        let runs_dir = self.state_dir.join("runs");
        match self.index.reconcile(&runs_dir) {
            Ok(outcome) if outcome.is_noop() => {}
            Ok(outcome) => tracing::info!(
                indexed = outcome.indexed.len(),
                forgotten = outcome.forgotten.len(),
                unreadable = outcome.unreadable.len(),
                total = self.index.count().unwrap_or(0),
                "run index reconciled against the bundles on disk"
            ),
            Err(error) => tracing::warn!(%error, "the run index could not be reconciled"),
        }
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    pub(crate) fn model(&self) -> &ScoringModel {
        &self.model
    }

    pub(crate) fn get(&self, id: &RunId) -> Option<Arc<RunHandle>> {
        self.runs
            .read()
            .ok()?
            .handles
            .iter()
            .find(|r| &r.id == id && self.visible(r))
            .cloned()
    }

    pub(crate) fn list(&self) -> Vec<RunSummary> {
        self.runs
            .read()
            .map(|runs| {
                runs.handles
                    .iter()
                    .rev()
                    .filter(|r| self.visible(r))
                    .map(|r| r.summary())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Close admission before cancelling the active run. A start racing with
    /// shutdown either registered its handle first or will see the closed gate.
    /// Retain no lock while the worker cleans up and seals its evidence.
    pub(crate) async fn shutdown(&self) {
        let active = {
            let mut runs = self
                .runs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            runs.shutting_down = true;
            runs.active().cloned()
        };
        if let Some(handle) = active {
            handle.cancel();
            handle.wait_for_terminal().await;
        }
    }

    /// A preview reserves nothing. Starting a run rechecks the machine.
    pub(crate) fn preview(&self, plan: &RunPlan) -> darcbench_protocol::events::PreflightCompleted {
        let inventory = Inventory::collect();
        plan.preview(
            &self.registry,
            &self.state_dir,
            &inventory,
            TelemetrySampler::new().cpu_thermals(),
        )
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        plan: RunPlan,
        force: bool,
    ) -> Result<Arc<RunHandle>, RunError> {
        self.start_with_delivery(plan, force, EventDelivery::Live)
    }

    pub(crate) fn start_with_delivery(
        self: &Arc<Self>,
        plan: RunPlan,
        force: bool,
        delivery: EventDelivery,
    ) -> Result<Arc<RunHandle>, RunError> {
        let refs: Vec<ModuleRef> = plan
            .modules
            .iter()
            .filter_map(|id| self.registry.get(id).map(|m| m.manifest().module_ref()))
            .collect();
        let id = RunId::try_new().map_err(|e| RunError::Internal(e.to_string()))?;
        let handle = RunHandle::with_delivery(id, plan.profile, refs, plan.cycle_target, delivery);

        // Claim the single-run slot atomically. Checking `active()` under a read
        // lock and inserting under a later write lock would let two concurrent
        // requests both observe an idle agent and both start a CPU-saturating
        // benchmark - which would then measure each other.
        let lease = {
            let mut runs = self
                .runs
                .write()
                .map_err(|_| RunError::Internal("run registry lock poisoned".into()))?;
            if runs.shutting_down {
                return Err(RunError::ShuttingDown);
            }
            if let Some(active) = runs.active() {
                return Err(RunError::AlreadyRunning(active.id.clone()));
            }
            let lease = crate::artifacts::operation_lock(&self.state_dir)
                .map_err(|error| RunError::Busy(error.to_string()))?;
            runs.handles.push(handle.clone());
            self.evict_replayable(&mut runs.handles);
            lease
        };

        let manager = self.clone();
        let task_handle = handle.clone();
        tokio::spawn(async move {
            let _lease = lease;
            manager.execute(task_handle, plan, force).await;
        });

        Ok(handle)
    }

    async fn execute(&self, handle: Arc<RunHandle>, plan: RunPlan, force: bool) {
        let inventory = Inventory::collect();
        let environment_digest = inventory.performance_digest();
        let state_dir = crate::config::planned_state_dir(&self.state_dir).ok();
        let mut params = plan.parameters(&self.registry, state_dir, &inventory);
        handle.emit(Event::RunCreated(RunCreated {
            profile: handle.profile,
            modules: handle.modules.clone(),
            agent_version: AGENT_VERSION.to_string(),
            scoring_model: self.model.version.clone(),
            environment_digest: environment_digest.clone(),
        }));

        // --- preflight ---------------------------------------------------
        handle.set_state(RunState::Preflight);
        let mut started = PreflightStarted {
            checks: vec![
                "modules.selected".into(),
                "modules.known".into(),
                "state.directory".into(),
                "storage.free_space".into(),
                "storage.results_space".into(),
                "storage.scratch_space".into(),
                "system.load".into(),
                "system.production".into(),
                "memory.swap".into(),
                "memory.allocation".into(),
                "run.retained_evidence".into(),
                "run.private_upload_size".into(),
                "run.batch_size".into(),
                "storage.wear".into(),
                "cpu.thermal".into(),
                "cpu.thermal_coverage".into(),
                "cpu.core_channels".into(),
                "memory.worker_budget".into(),
                "environment.scope".into(),
                "environment.load_ceiling".into(),
                "environment.cpu_affinity".into(),
                "environment.cgroup_cpu".into(),
                "process.privileges".into(),
            ],
        };
        if plan.require_all {
            started
                .checks
                .extend(["system.require_idle".into(), "modules.require_all".into()]);
        }
        handle.emit(Event::PreflightStarted(started));

        let sampler = TelemetrySampler::new();
        let mut preflight = plan.preflight(
            &self.registry,
            state_dir,
            &inventory,
            &params,
            force,
            sampler.cpu_thermals(),
        );
        if plan.require_all && preflight.passed {
            // A local daemon can take seconds to answer. Keep signal handling
            // live and include probe failures in the signed preflight event.
            let ids = plan.modules.clone();
            let active = handle.clone();
            let checks = tokio::task::spawn_blocking(move || {
                darcbench_modules::prerequisites::check(&ids, || active.is_cancelled())
            })
            .await
            .unwrap_or_default();
            crate::preflight::record_probes(&mut preflight, &plan.modules, &checks);
        }
        let passed = preflight.passed;
        let mut write_budget = plan.cycle_target.and_then(|_| {
            let storage = plan
                .modules
                .iter()
                .find(|id| id.as_str() == "storage.mixed")?;
            let per_pass = self
                .registry
                .get(storage)?
                .estimated_write_volume_bytes(&params);
            Some(StorageBudget {
                remaining: preflight.estimated_write_volume_bytes,
                per_pass,
            })
        });
        #[cfg(test)]
        if let Some(budget) = self.storage_budget.lock().ok().and_then(|mut b| b.take()) {
            write_budget = Some(budget);
        }
        #[cfg(test)]
        if !passed {
            // Keep test failures actionable without logging the inventory,
            // exact capacities, service names, paths or free-form messages.
            eprintln!("Preflight refused the test run (risk {:?})", preflight.risk);
            for finding in &preflight.findings {
                eprintln!(
                    "{} {:?} blocking={}",
                    finding.check, finding.severity, finding.blocking
                );
            }
        }
        handle.emit(Event::PreflightCompleted(preflight));

        if !passed {
            self.finalise(
                &handle,
                plan.workload,
                inventory,
                environment_digest,
                RunState::Failed,
                Vec::new(),
            )
            .await;
            return;
        }

        // Never reuse a fixture or an abandoned build from another run.
        let scratch = self.state_dir.join("scratch");
        let working = scratch.join(handle.id.as_str());
        if let Err(error) = crate::config::ensure_private_directory(&scratch)
            .and_then(|()| crate::config::create_private_directory(&working))
            .and_then(|()| std::fs::File::open(&scratch)?.sync_all())
            .and_then(|()| std::fs::File::open(&self.state_dir)?.sync_all())
        {
            tracing::error!(%error, "could not prepare isolated scratch directory");
            #[cfg(test)]
            eprintln!("Test scratch setup failed ({:?})", error.kind());
            self.finalise(
                &handle,
                plan.workload,
                inventory,
                environment_digest,
                RunState::Failed,
                Vec::new(),
            )
            .await;
            return;
        }
        params.scratch_dir = Some(working.clone());

        // --- telemetry ------------------------------------------------------
        handle.set_state(RunState::Running);
        let allocation = CpuAllocation::from_inventory(&inventory);
        let cycling = handle.cycle_target.map(|_| &allocation);
        let telemetry_task = self
            .spawn_telemetry(
                handle.clone(),
                allocation.clone(),
                LoadGuard::for_inventory(&inventory),
                sampler,
            )
            .await;

        // --- modules ---------------------------------------------------------
        //
        // One pass for every profile but `endurance`, which repeats the set in
        // cycles until its target elapses. Cycling is the whole mechanism behind
        // the profile: a decline that takes forty minutes to appear cannot be
        // seen by measuring harder for three, and `docs/MARKET-RESEARCH.md` is
        // blunt about the consequence - *"a 3-minute benchmark on a T-series
        // instance measures the credit balance, not the instance."*
        let started = Instant::now();
        let mut cycle: u32 = 0;
        let mut cycle_windows = Vec::new();
        let mut provisional = ProvisionalScores::default();
        let evidence_plan = handle.cycle_target.map(|_| {
            crate::evidence_cost::EvidencePlan::new(&plan.modules, &self.registry, &params)
        });
        let initial_memory = inventory
            .platform
            .effective_available_memory(inventory.memory.checked_available_bytes());
        let mut failed = false;
        while !handle.is_cancelled() {
            if let Some(warning) =
                cycling.and_then(|initial| allocation_change(initial, &CpuAllocation::current()))
            {
                handle.stop_with_reason(&warning.message);
                break;
            }
            if let Some(evidence) = evidence_plan {
                let logged = handle
                    .record
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .ndjson
                    .len();
                let results = self.state_dir.join("runs");
                let restore_bytes = handle
                    .results
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .restore_bytes();
                if let Err(reason) = evidence.check_next(
                    cycle,
                    started.elapsed(),
                    crate::evidence_cost::Retained {
                        logged,
                        restore_bytes,
                    },
                    initial_memory,
                    darcbench_inventory::platform::available_memory_now(),
                    crate::evidence_cost::ResultsSpace::at(&results),
                ) {
                    handle.stop_with_reason(reason);
                    break;
                }
            }
            if write_budget
                .as_mut()
                .is_some_and(|budget| !budget.reserve())
            {
                // A disk faster than the pessimistic pass estimate spends the
                // allowance before the clock. Reaching a limit the operator
                // agreed to is a planned stop. The cycles already measured
                // stand, unless there are too few to compare.
                failed = cycle < MIN_ENDURANCE_CYCLES;
                if let Ok(mut reason) = handle.stopped_because.write() {
                    *reason = Some(darcbench_report::bundle::WRITE_ALLOWANCE_SPENT.into());
                }
                break;
            }
            if cycle > 0 {
                // Outside timed modules and telemetry windows, only once the
                // uncompressed record has passed the next-cycle space checks.
                handle
                    .record
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .ndjson
                    .seal();
                if handle.is_cancelled() {
                    break;
                }
            }
            let window_start = handle.cycle_target.map(|_| handle.telemetry_count());
            let progress = self
                .run_cycle(
                    &handle,
                    &mut provisional,
                    &params,
                    cycle,
                    &allocation,
                    &inventory.cpu,
                )
                .await;
            if let Some(warning) =
                cycling.and_then(|initial| allocation_change(initial, &CpuAllocation::current()))
            {
                handle.stop_with_reason(&warning.message);
            }
            if let Some(start) = window_start {
                cycle_windows.push(CycleWindow {
                    cycle,
                    start,
                    end: handle.telemetry_count(),
                });
            }
            if let Some(budget) = &mut write_budget {
                if let Ok(results) = handle.results.lock() {
                    if let Some(result) = results
                        .scoring_view()
                        .iter()
                        .rev()
                        .take_while(|r| r.cycle == cycle)
                        .find(|r| {
                            r.module.id.as_str() == "storage.mixed"
                                && matches!(
                                    r.status,
                                    ModuleStatus::Completed | ModuleStatus::Degraded
                                )
                        })
                    {
                        let counter =
                            |key: &str| result.context.get(key).and_then(serde_json::Value::as_u64);
                        budget.settle(
                            counter("logical_write_limit_bytes"),
                            counter("logical_write_bytes"),
                        );
                    }
                }
            }
            cycle += 1;
            if !progress {
                // Replaying an entirely failed cycle can fill the run's
                // evidence buffers in seconds. Keep the failed attempts.
                failed = true;
                break;
            }
            let Some(target) = handle.cycle_target else {
                break;
            };
            if handle.is_cancelled() {
                break;
            }
            let elapsed = started.elapsed();
            // Retention needs two points. The second cycle can overshoot
            // the requested target substantially on a slow machine. All
            // admission checks and the independent watchdog still apply.
            if cycle < MIN_ENDURANCE_CYCLES {
                continue;
            }
            // Past the minimum, the next cycle starts only if there is room for
            // it. Checking `elapsed < target` instead would start a cycle at
            // 59 minutes of a 60-minute target and overshoot by a whole cycle;
            // an operator who asked for an hour of their server should get an
            // hour of it.
            let projected = elapsed + (elapsed / cycle);
            if projected > target {
                break;
            }
        }

        if let Some(task) = telemetry_task {
            task.abort();
            // No new event can race with the signed event-prefix digest.
            if task.await.is_err_and(|failure| failure.is_panic()) {
                handle.stop_with_reason("The watchdog stopped unexpectedly.");
            }
        }
        let final_state = if handle.is_cancelled() {
            RunState::Cancelled
        } else if failed {
            RunState::Failed
        } else {
            RunState::Completed
        };
        self.finalise(
            &handle,
            plan.workload,
            inventory,
            environment_digest,
            final_state,
            cycle_windows,
        )
        .await;
        // Leave the run ID discoverable until the final directory exists.
        // Never remove a non-empty scratch directory or its recovery labels.
        if handle.published.get().is_some() {
            if let Err(error) = std::fs::remove_dir(&working) {
                tracing::warn!(%error, "retaining non-empty or inaccessible run scratch");
            }
        }
    }

    /// Runs the module set once, appending each result tagged with `cycle`.
    async fn run_cycle(
        &self,
        handle: &Arc<RunHandle>,
        provisional: &mut ProvisionalScores,
        params: &ModuleParams,
        cycle: u32,
        allocation: &CpuAllocation,
        cpu: &CpuInfo,
    ) -> bool {
        let mut progress = false;
        handle.completed_in_cycle.store(0, Ordering::Relaxed);
        let total = handle.modules.len() as u32;
        for (index, planned) in handle.modules.iter().enumerate() {
            let module_id = &planned.id;
            if handle.is_cancelled() {
                break;
            }
            let Some(module) = self.registry.get(module_id) else {
                continue;
            };
            let module_ref = module.manifest().module_ref();
            let lifecycle = |phase: Option<&str>| ModuleLifecycle {
                module: module_ref.clone(),
                index: index as u32,
                total,
                phase: phase.map(str::to_string),
            };

            handle.begin_module(
                module_id.clone(),
                module.workload_runs_outside_this_process(),
            );
            handle.emit(Event::ModuleQueued(lifecycle(None)));
            handle.emit(Event::ModulePreparing(lifecycle(Some("calibration"))));
            handle.emit(Event::ModuleWarmup(lifecycle(Some("warmup"))));
            handle.emit(Event::ModuleStarted(lifecycle(Some("measure"))));

            let started_at = darcbench_protocol::Timestamp::now();
            let module_start = Instant::now();
            let reporter = RunReporter {
                handle: handle.clone(),
                module: module_id.clone(),
            };
            let module_for_task = module.clone();
            let params_for_task = params.clone();
            let expected = allocation.clone();
            let memory_cpu = (module_id.as_str() == darcbench_modules::memory_bandwidth::MODULE_ID)
                .then(|| cpu.clone());

            // Benchmarks are CPU-bound and must never run on the async
            // runtime's worker threads: they would starve the HTTP server and
            // the telemetry sampler, and the run would appear frozen in the UI.
            let outcome = tokio::task::spawn_blocking(move || {
                reporter.run_on_coordinator(&expected, CpuAllocation::current, || {
                    let scope = memory_cpu
                        .as_ref()
                        .map(|cpu| (cpu, MemoryScope::observe(cpu, &params_for_task)));
                    let peak = module_for_task.estimated_peak_memory_bytes(&params_for_task);
                    reporter.check_memory(peak)?;
                    let mut output = module_for_task.run(&params_for_task, &reporter)?;
                    if let Some((cpu, scope)) = scope {
                        scope.record(cpu, &mut output, &reporter);
                    }
                    Ok(output)
                })
            })
            .await;

            let duration_ms = module_start.elapsed().as_secs_f64() * 1000.0;
            let finished_at = darcbench_protocol::Timestamp::now();
            let observed = handle.finish_module();
            // An interrupted module is still an observed attempt. Keep the
            // timing and any contention even when it produced no final metrics.
            // In-flight samples remain in the signed event prefix.
            let incomplete = |status, error, warnings, context| {
                let mut results = handle
                    .results
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                results.push_incomplete(ModuleResult {
                    module: module_ref.clone(),
                    status,
                    cycle,
                    started_at,
                    finished_at,
                    duration_ms,
                    metrics: Vec::new(),
                    warnings,
                    error,
                    context,
                });
            };

            match outcome {
                Ok(Ok(mut output)) => {
                    progress |= !output.metrics.is_empty();
                    // Appended before the degradation check below, so external
                    // load degrades the result by the same rule every other
                    // measurement-invalidating warning does rather than by a
                    // second, parallel one.
                    output.warnings.extend(observed);
                    // A module that raised any measurement-invalidating warning
                    // is `Degraded`, whatever the warning was. Checking only for
                    // high variance meant a module could promise a downgrade in
                    // its manifest - "rejected as timer-noise dominated", "a
                    // cache-contaminated working set downgrades the result" -
                    // and then not get one.
                    let degraded = output.warnings.iter().any(|w| w.code.degrades_result());
                    let result = ModuleResult {
                        module: module_ref.clone(),
                        status: if degraded {
                            ModuleStatus::Degraded
                        } else {
                            ModuleStatus::Completed
                        },
                        cycle,
                        started_at,
                        finished_at,
                        duration_ms,
                        metrics: output.metrics,
                        warnings: output.warnings,
                        error: None,
                        context: output.context,
                    };
                    let result = handle
                        .results
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .completed(result, handle.cycle_target.is_some());
                    handle.completed_in_cycle.fetch_add(1, Ordering::Relaxed);
                    handle.emit(Event::ModuleCompleted(Box::new(ModuleCompletedEvent {
                        result,
                    })));
                    self.emit_provisional_score(handle, provisional);
                }
                Ok(Err(error)) => {
                    let (error, context) = error.into_parts();
                    if matches!(error, ModuleError::Cancelled) {
                        incomplete(ModuleStatus::Cancelled, None, observed, context);
                        handle.cancel();
                        handle.emit(Event::ModuleCancelled(lifecycle(None)));
                        break;
                    }
                    let message = error.to_string();
                    incomplete(
                        ModuleStatus::Failed,
                        Some(message.clone()),
                        observed,
                        context,
                    );
                    handle.emit(Event::ModuleFailed(ModuleFailedEvent {
                        module: module_ref.clone(),
                        error: message,
                        fatal: handle.is_cancelled(),
                    }));
                }
                Err(join_error) => {
                    // A worker panic invalidates the cycle even if some of its
                    // earlier modules produced usable results. Do not repeat it.
                    tracing::error!(%join_error, "module worker did not complete");
                    let message = "The module worker did not complete.";
                    incomplete(
                        ModuleStatus::Failed,
                        Some(message.into()),
                        observed,
                        Default::default(),
                    );
                    handle.emit(Event::ModuleFailed(ModuleFailedEvent {
                        module: module_ref.clone(),
                        error: message.into(),
                        fatal: true,
                    }));
                    return false;
                }
            }
        }
        progress
    }

    async fn spawn_telemetry(
        &self,
        handle: Arc<RunHandle>,
        allocation: CpuAllocation,
        guard: LoadGuard,
        mut sampler: TelemetrySampler,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mut watchdog = Watchdog::new(guard);
        if let Ok(mut guards) = handle.guards_not_enforced.write() {
            *guards = watchdog.disclosures();
        }
        // Finish the first observation before queuing any module. Temperatures
        // are meaningful even though CPU and I/O need two counter readings.
        let baseline = tokio::task::spawn_blocking(move || {
            let first = sampler.sample();
            (sampler, first)
        })
        .await;
        let Ok((mut sampler, first)) = baseline else {
            handle.stop_with_reason("The watchdog could not establish its initial observation.");
            return None;
        };
        if !watchdog.observe(&handle, first, None, None) {
            return None;
        }
        Some(tokio::spawn(async move {
            // Tokio intervals tick immediately. A near-zero first delta
            // distorts peaks, especially when comparing a burst to steady load.
            let cadence = std::time::Duration::from_millis(TELEMETRY_INTERVAL_MS);
            let mut ticker =
                tokio::time::interval_at(tokio::time::Instant::now() + cadence, cadence);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut ticks: u64 = 0;

            loop {
                ticker.tick().await;
                if handle.state().is_terminal() {
                    return;
                }
                let started = handle.telemetry_scope();
                let snapshot = tokio::task::block_in_place(|| {
                    sampler.sample_with_interpreter(&handle.interpreter)
                });
                let change = if handle.cycle_target.is_some() {
                    allocation_change(&allocation, &sampler.cpu_allocation())
                } else {
                    // The async sampler's affinity need not be the workload
                    // thread's. Reuse the budget chain already read here.
                    let (quota, budgets) = sampler.cpu_budget();
                    if let Some(change) = quota_change(&allocation, quota, budgets) {
                        handle.sampled_quota(&started, change);
                    }
                    None
                };
                if !watchdog.observe(&handle, snapshot, Some(started), change) {
                    return;
                }
                // A heartbeat every 10 s lets a client distinguish "nothing is
                // happening" from "the connection died".
                ticks += 1;
                if ticks.is_multiple_of(10) {
                    handle.emit(Event::Heartbeat(Heartbeat {
                        state: handle.state(),
                        last_seq: handle.last_seq(),
                    }));
                }
            }
        }))
    }

    /// Release the results lock before publishing. Full retention analysis
    /// only runs once at finalisation on an ordered run.
    fn emit_provisional_score(&self, handle: &RunHandle, provisional: &mut ProvisionalScores) {
        let event = {
            let results = handle
                .results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let attempts = results.scoring_view();
            provisional
                .event(&self.model, handle.profile, attempts)
                .unwrap_or_else(|| {
                    tracing::error!("unexpected result order during live scoring");
                    self.model
                        .score_run(handle.profile, attempts)
                        .to_event(true)
                })
        };
        handle.emit(Event::ScoreProvisional(event));
    }

    async fn finalise(
        &self,
        handle: &Arc<RunHandle>,
        workload: Profile,
        inventory: Inventory,
        environment_digest: String,
        state: RunState,
        cycle_windows: Vec<CycleWindow>,
    ) {
        handle.set_state(RunState::Finalizing);

        let mut results = std::mem::take(
            &mut *handle
                .results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_results();
        let card = self.model.score_run(handle.profile, &results);

        // The sampler has joined. Release its working series before signing.
        // The full telemetry remains in the event record even on a failed save.
        let (telemetry_summary, sustained_diagnosis) = {
            let t = std::mem::take(
                &mut *handle
                    .telemetry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            t.finish(card.sustained.as_ref(), &results, cycle_windows)
        };

        handle.emit(Event::ScoreFinal(card.to_event(false)));

        let finished_at = darcbench_protocol::Timestamp::now();
        let events_digest = handle
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .digest_so_far();
        let event_count = handle.last_seq() + 1;

        // Checked here rather than trusted, because a manifest's comparability
        // list is a claim about the bundle and this is where the bundle
        // exists. See `RunRecord::comparability_not_recorded` for what an
        // audit of a live bundle found the first time anyone looked.
        let meta = BundleMeta::new(AGENT_VERSION);
        let environment_json = darcbench_inventory::redact::with_policy(
            darcbench_inventory::redact::RedactionPolicy::Redact,
            || serde_json::to_value(&inventory).unwrap_or(serde_json::Value::Null),
        );
        let registry = self.registry.clone();
        let comparability_not_recorded = darcbench_report::bundle::attach_comparability_records(
            &mut results,
            &meta,
            &environment_json,
            &|id| {
                registry
                    .get(id)
                    .map(|module| module.manifest().comparability.clone())
                    .unwrap_or_default()
            },
        );

        let mut bundle = Bundle {
            meta,
            run: RunRecord {
                workload_profile: Some(workload),
                cycle_target_minutes: handle
                    .cycle_target
                    .map(|target| (target.as_secs() / 60) as u32),
                run_id: handle.id.clone(),
                profile: handle.profile,
                state,
                started_at: handle.created_at,
                finished_at,
                duration_ms: handle.started.elapsed().as_millis() as u64,
                modules: handle.modules.clone(),
                environment_digest,
                events_digest,
                event_count,
                guards_not_enforced: handle.guards_not_enforced(),
                comparability_not_recorded,
                stopped_because: handle
                    .stopped_because
                    .read()
                    .ok()
                    .and_then(|reason| reason.clone()),
            },
            environment: inventory,
            modules: results,
            scores: card,
            sustained_diagnosis,
            verdict: darcbench_protocol::Verdict {
                state: ResultState::Local,
                reasons: vec![],
                validator_version: darcbench_report::validate::VALIDATOR_VERSION.to_string(),
            },
            telemetry: telemetry_summary,
            signature: None,
        };

        // No emitter remains at this point. Prepare the final two events
        // once, serialize them into the log and publish them only when all
        // three artifacts are visible under the final run id.
        bundle.verdict = validate_bundle(&bundle, false).verdict;
        let result = bundle
            .sign(&self.key)
            .map_err(|error| RunError::Internal(format!("bundle signing failed: {error}")))
            .and_then(|()| self.persist(handle, &bundle));
        match result {
            Ok(PublishedRun { tail, sync_error }) => {
                if let Some(error) = sync_error {
                    handle.durability_unconfirmed.store(true, Ordering::Release);
                    tracing::error!(
                        %error,
                        run_id = %handle.id,
                        "run artifacts are visible but the parent directory could not be synced. \
                         Durability is unconfirmed. Copy the artifacts to reliable storage."
                    );
                }
                handle.bundle.get_or_init(|| bundle);
                let mut events = handle
                    .events
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for envelope in tail {
                    handle.dispatch(&mut events, envelope);
                }
                // The visible record now replaces this full copy. Keep the
                // bounded replay queue for viewers already following the run.
                handle
                    .record
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .ndjson = Default::default();
                handle.set_state(state);
            }
            Err(error) => {
                tracing::error!(%error, "run evidence was not committed");
                // Preserve the measurements in memory without claiming the
                // original run succeeded or announcing a nonexistent report.
                bundle.run.state = RunState::Failed;
                bundle.run.stopped_because =
                    Some("The signed run artifacts could not be saved.".into());
                bundle.signature = None;
                bundle.verdict = validate_bundle(&bundle, false).verdict;
                let failed = Self::completed(&bundle, event_count);
                if bundle.sign(&self.key).is_ok() {
                    handle.bundle.get_or_init(|| bundle);
                }
                handle.emit(failed);
                handle.set_state(RunState::Failed);
            }
        }
    }

    fn completed(bundle: &Bundle, final_seq: u64) -> Event {
        Event::RunCompleted(RunCompleted {
            state: bundle.run.state,
            verdict: bundle.verdict.clone(),
            duration_ms: bundle.run.duration_ms,
            modules_completed: bundle
                .modules
                .iter()
                .filter(|m| matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded))
                .count() as u32,
            modules_failed: bundle
                .modules
                .iter()
                .filter(|m| m.status == ModuleStatus::Failed)
                .count() as u32,
            final_seq,
        })
    }

    /// The signed prefix includes score.final. The last two log entries
    /// reference the signed bundle and therefore lie outside that prefix.
    fn persist(&self, handle: &RunHandle, bundle: &Bundle) -> Result<PublishedRun, RunError> {
        use crate::artifacts::write_new;
        use std::io::Write;

        let runs = self.state_dir.join("runs");
        crate::config::ensure_private_directory(&runs)?;
        let logged_bytes = {
            let record = handle
                .record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if record.failed || handle.seq.load(Ordering::Relaxed) != bundle.run.event_count {
                return Err(RunError::Internal("event stream is incomplete".into()));
            }
            record.ndjson.len()
        };
        let digest = bundle
            .digest()
            .map_err(|error| RunError::Internal(format!("digest failed: {error}")))?;
        let html = darcbench_report::html::render(bundle);
        let expected = bundle.pretty_json_len()?;
        crate::evidence_cost::ResultsSpace::at(&runs).check_commit(
            expected,
            html.len() as u64,
            logged_bytes,
            darcbench_inventory::platform::available_memory_now(),
        )?;
        let dir = runs.join(format!(".{}.partial", handle.id));
        let final_dir = self.run_dir(&handle.id);
        crate::config::create_private_directory(&dir)?;
        let published = {
            let file = crate::config::new_private_file(&dir.join("bundle.json"))?;
            let mut writer = std::io::BufWriter::new(file);
            serde_json::to_writer_pretty(&mut writer, bundle).map_err(std::io::Error::other)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            writer.get_ref().metadata()?
        };
        let bytes = published.len();
        if bytes != expected {
            return Err(RunError::Internal(
                "serialized bundle size changed during commit".into(),
            ));
        }
        let first = bundle.run.event_count;
        let tail = [
            handle.envelope(
                first,
                Event::ReportGenerated(ReportGenerated {
                    formats: vec!["json".into(), "html".into()],
                    bundle_sha256: digest,
                    bytes,
                }),
            ),
            handle.envelope(first + 1, Self::completed(bundle, first + 1)),
        ];
        write_new(&dir.join("report.html"), html.as_bytes())?;
        drop(html);
        {
            let record = handle
                .record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if record.failed || handle.seq.load(Ordering::Relaxed) != first {
                return Err(RunError::Internal("event stream is incomplete".into()));
            }
            let mut file = crate::config::new_private_file(&dir.join("events.ndjson"))?;
            record.ndjson.write_to(&mut file)?;
            for event in &tail {
                serde_json::to_writer(&mut file, event).map_err(std::io::Error::other)?;
                file.write_all(b"\n")?;
            }
            file.sync_all()?;
        }
        std::fs::File::open(&dir)?.sync_all()?;
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{renameat_with, RenameFlags, CWD};
            renameat_with(CWD, &dir, CWD, &final_dir, RenameFlags::NOREPLACE)
                .map_err(std::io::Error::from)?;
        }
        #[cfg(not(target_os = "linux"))]
        std::fs::rename(dir, &final_dir)?;
        // No errors may escape after the rename. Another reader could
        // already have verified this signature and its terminal log.
        let _ = handle.published.set(published);
        let sync_error = self.sync_runs(&runs).err();
        // The SQLite index is a recoverable cache of the committed bundle.
        if let Err(error) = self.index.record(bundle, &final_dir.join("bundle.json")) {
            tracing::warn!(%error, "the next reconciliation will retry indexing this run");
        }
        Ok(PublishedRun { tail, sync_error })
    }

    fn sync_runs(&self, runs: &std::path::Path) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_runs_sync.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("injected directory sync failure"));
        }
        std::fs::File::open(runs)?.sync_all()
    }

    /// Starts a run and waits for it, with nothing in between.
    ///
    /// `darcbench run` no longer takes this path: it needs the run to be
    /// *observable* while it happens, so it calls `start` and then folds the
    /// event stream itself (see `crate::tui` and `crate::follow`). What is left
    /// is the shape every test wants - start it, wait, assert on the bundle -
    /// so it stays, scoped to tests rather than deleted and re-written inline
    /// in each of them.
    #[cfg(test)]
    pub(crate) async fn run_to_completion(
        self: &Arc<Self>,
        profile: Profile,
        modules: Option<Vec<ModuleId>>,
        duration_minutes: Option<u32>,
    ) -> Result<Arc<RunHandle>, RunError> {
        let plan = RunPlan::resolve(&self.registry, profile, modules, duration_minutes)?;
        let handle = self.start(plan, false)?;
        handle.wait_for_terminal().await;
        Ok(handle)
    }
}

/// The agent creates the private per-run directory after preflight. Even
/// one filesystem block can invalidate a fixture exactly at the 1/8 limit.
/// This is an allowance for metadata, not a guarantee about concurrent use.
/// The module still checks the actual free space on its open file.
fn scratch_payload(free: u64) -> u64 {
    free.saturating_sub(1 << 20)
}

/// Projects the inventory onto the facts modules are allowed to see.
///
/// `darcbench-modules` deliberately does not depend on `darcbench-inventory`:
/// a workload crate that can read `/proc` is a workload crate that can grow a
/// dependency on the machine it is measuring. The agent, which already
/// collected the inventory for the bundle, hands over the few numbers a module
/// needs to size its work - which is how the methodology's requirement that
/// "the cache topology captured in inventory is used to size them" is actually
/// satisfied.
fn machine_facts(inventory: &Inventory, scratch: Option<&StatePath>) -> MachineFacts {
    // The largest reported cache is the last level, whatever it is called: a
    // machine with no L3 must size against its L2 rather than against nothing.
    let last_level_cache_bytes = inventory
        .cpu
        .caches
        .iter()
        .map(|cache| cache.size_bytes)
        .max()
        .filter(|bytes| *bytes > 0);
    let l2_cache_bytes = inventory
        .cpu
        .caches
        .iter()
        .find(|cache| cache.level == "L2")
        .map(|cache| cache.size_bytes)
        .filter(|bytes| *bytes > 0);

    MachineFacts {
        last_level_cache_bytes,
        l2_cache_bytes,
        evidence_reserve_bytes: 0,
        // `MemAvailable`, not `MemFree`: the point is what a fresh allocation
        // can actually get without pushing the host into reclaim.
        available_bytes: Some(
            inventory
                .platform
                .effective_available_memory(inventory.memory.checked_available_bytes()),
        )
        .filter(|bytes| *bytes > 0),
        numa_nodes: inventory.cpu.numa_nodes,
        // Measured on the filesystem that will actually hold the scratch files,
        // which on a real host is often not the one holding `/`. Unknown stays
        // `None` and every consumer treats that as unsafe, never as unlimited.
        free_scratch_bytes: scratch.and_then(|dir| {
            darcbench_inventory::storage::StorageInfo::available_bytes_for_or_ancestor(
                dir.as_path(),
            )
            .map(scratch_payload)
        }),
    }
}

/// The projected evidence is one source of growth. Cover at least 1/16
/// of effective headroom even on larger machines. Keep the same plan
/// across cycles and the independent 25% live check before every shape.
fn memory_planning_bytes(available: u64, evidence: u64) -> u64 {
    available.saturating_sub((available / 16).max(evidence))
}

impl RunReporter {
    /// The blocking thread executes single-worker loads and gives newly
    /// spawned workers their initial affinity. Sweeping the async runtime's
    /// threads alone cannot establish its placement. Keep both observations
    /// outside the timed repetitions and preserve any completed work.
    fn run_on_coordinator(
        &self,
        expected: &CpuAllocation,
        mut observe: impl FnMut() -> CpuAllocation,
        run: impl FnOnce() -> Result<ModuleOutput, ModuleError>,
    ) -> Result<ModuleOutput, ModuleError> {
        let mut check = || {
            if let Some(mut warning) = allocation_change(expected, &observe()) {
                warning
                    .message
                    .push_str(" Detected on the workload coordinator.");
                if self.handle.cycle_target.is_some() {
                    self.request_stop(&warning.message);
                }
                self.handle.note_allocation(&self.module, warning);
            }
        };
        check();
        if self.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let result = run();
        check();
        result
    }

    fn check_live_memory(&self, peak: u64, available: u64) -> Result<(), ModuleError> {
        use darcbench_modules::memory_bandwidth;
        let (exceeds, ceiling) = if self.module.as_str() == memory_bandwidth::MODULE_ID {
            (
                peak > memory_bandwidth::buffer_budget_bytes(available),
                memory_bandwidth::MEMORY_BUDGET_FRACTION,
            )
        } else {
            let share = darcbench_modules::MEMORY_BLOCK_SHARE;
            (peak as f64 > available as f64 * share, share)
        };
        if peak > 0 && (available == 0 || exceeds) {
            let reason = format!(
                "Stopped before allocating {peak} bytes for {}. That would exceed the {:.0}% limit with {available} bytes currently available.",
                self.module, ceiling * 100.0
            );
            self.request_stop(&reason);
            self.warn(Warning {
                code: WarningCode::MemoryPressure,
                message: reason.clone(),
                metric_key: None,
            });
            return Err(ModuleError::Precondition(reason));
        }
        Ok(())
    }
}

/// Both the running process and its SQLite projection use completion in the
/// latest pass. Starting a second pass must not leave the display at 100%.
pub(crate) fn cycle_progress(results: &[ModuleResult], planned: usize, cycle: u32) -> f64 {
    let completed = results
        .iter()
        .filter(|r| {
            r.cycle == cycle && matches!(r.status, ModuleStatus::Completed | ModuleStatus::Degraded)
        })
        .count();
    completion_share(completed, planned)
}

fn completion_share(completed: usize, planned: usize) -> f64 {
    completed.min(planned) as f64 / planned.max(1) as f64
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    fn manager() -> Arc<RunManager> {
        let dir = std::env::temp_dir().join(format!(
            "darcbench-runner-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        crate::config::prepare_state_dir(&dir).unwrap();
        let key = Arc::new(AgentKey::load_or_create(&dir.join("agent.key")).expect("keygen"));
        crate::config::mark_state_dir(&dir).unwrap();
        Arc::new(RunManager::new(dir, key))
    }

    impl RunHandle {
        /// Emit events of about a kilobyte, as fast as this thread can.
        pub(crate) fn emit_test_events(&self, count: usize) {
            for _ in 0..count {
                self.emit(Event::ModuleWarning(ModuleWarningEvent {
                    module: ModuleId::new("cpu.mixed").unwrap(),
                    warning: Warning {
                        code: WarningCode::HighVariance,
                        message: "x".repeat(1024),
                        metric_key: None,
                    },
                }));
            }
        }
    }

    impl RunManager {
        /// A run in progress that nothing drives, for tests of its observers.
        pub(crate) fn open_test_run(&self) -> Arc<RunHandle> {
            let handle = RunHandle::new(RunId::try_new().unwrap(), Profile::Quick, vec![], None);
            self.runs.write().unwrap().handles.push(handle.clone());
            handle
        }

        /// Publish an owned, signed record through the same rename and index
        /// path as a real run, without executing any benchmark in this test.
        pub(crate) fn publish_test_run(&self, age_seconds: u64) -> RunId {
            let mut bundle: Bundle = serde_json::from_str(include_str!(
                "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
            ))
            .unwrap();
            let id = RunId::try_new().unwrap();
            bundle.run.run_id = id.clone();
            bundle.run.finished_at = darcbench_protocol::Timestamp::now()
                .checked_sub(Duration::from_secs(age_seconds))
                .unwrap();
            let handle = RunHandle::new(
                id.clone(),
                bundle.run.profile,
                bundle.run.modules.clone(),
                None,
            );
            bundle.run.event_count = 0;
            bundle.run.events_digest = handle.record.lock().unwrap().digest_so_far();
            bundle.sign(&self.key).unwrap();
            self.persist(&handle, &bundle).unwrap();
            assert!(handle.bundle.set(bundle).is_ok());
            handle.set_state(RunState::Completed);
            self.runs.write().unwrap().handles.push(handle);
            id
        }
    }

    /// The cheapest module set that still exercises the whole pipeline.
    ///
    /// Tests about the *orchestrator* - event ordering, artifacts, replay -
    /// do not need every registered module to run, and running them all would
    /// make the suite scale with the module catalogue rather than with what is
    /// under test. The E2E script exercises the entire Quick profile.
    fn one_module() -> Option<Vec<ModuleId>> {
        Some(vec![ModuleId::new("cpu.mixed").expect("id")])
    }

    fn quick_plan(manager: &RunManager) -> RunPlan {
        RunPlan::resolve(manager.registry(), Profile::Quick, None, None).expect("quick")
    }

    #[tokio::test]
    async fn failed_commit_never_announces_an_artifact_or_success() {
        let manager = manager();
        let handle = RunHandle::new(RunId::try_new().unwrap(), Profile::Quick, vec![], None);
        let runs = manager.state_dir.join("runs");
        crate::config::create_private_directory(&runs).unwrap();
        let reserved = runs.join(format!(".{}.partial", handle.id));
        crate::artifacts::write_new(&reserved, b"sentinel").unwrap();
        manager
            .finalise(
                &handle,
                Profile::Quick,
                Inventory::collect(),
                "test".into(),
                RunState::Completed,
                Vec::new(),
            )
            .await;
        assert_eq!(handle.state(), RunState::Failed);
        assert!(handle.published.get().is_none());
        assert!(manager.visible(&handle));
        let failed = handle.bundle().expect("recoverable failure evidence");
        assert!(handle.record.lock().unwrap().ndjson.len() > 0);
        assert_eq!(failed.run.state, RunState::Failed);
        assert_eq!(failed.verdict.state, ResultState::Invalid);
        failed.verify_signature().unwrap();
        assert_eq!(std::fs::read(&reserved).unwrap(), b"sentinel");
        assert!(!manager.run_dir(&handle.id).exists());
        let events = handle.events_since(None).unwrap();
        assert!(!events
            .iter()
            .any(|e| matches!(e.event, Event::ReportGenerated(_))));
        assert!(matches!(&events.last().unwrap().event,
            Event::RunCompleted(end) if end.state == RunState::Failed));
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[test]
    fn creating_the_run_directory_does_not_spend_the_fixtures_space_share() {
        use darcbench_modules::storage_mixed::Plan;
        for mib in [2_912, 4_096, 16_384] {
            let free = mib << 20;
            let old = Plan::for_free_space(Some(free));
            assert!(!old.fits_in(Some(free - 4096)));
            let reserved = scratch_payload(free);
            let planned = Plan::for_free_space(Some(reserved));
            assert_eq!(planned.fixture_bytes, old.fixture_bytes - (1 << 20));
            assert!(planned.fits_in(Some(reserved)));
            assert!(planned.fits_in(Some(free - 4096)));
            assert!(!planned.fits_in(Some(planned.fixture_bytes * 8 - 1)));
        }
        assert_eq!(scratch_payload(4096), 0);
        assert!(!Plan::for_free_space(None).fits_in(None));
    }

    #[test]
    fn only_storage_plans_retain_the_initial_disk_inventory() {
        let registry = Registry::builtin();
        let mut inventory = Inventory::collect();
        inventory.storage.devices = vec![darcbench_inventory::storage::BlockDevice {
            name: "vda".into(),
            size_bytes: 4 << 30,
            model: None,
            rotational: None,
            transport: "virtio".into(),
            scheduler: None,
            queue_depth: None,
            physical_block_size: None,
        }];
        let plan = RunPlan::resolve(&registry, Profile::Quick, None, None).unwrap();
        let params = plan.parameters(&registry, None, &inventory);
        inventory.storage.devices[0].size_bytes *= 2;
        assert_eq!(&*params.scratch_disks, &[("vda".to_string(), 4 << 30)]);
        let plan = RunPlan::resolve(&registry, Profile::Quick, one_module(), None).unwrap();
        assert!(plan
            .parameters(&registry, None, &inventory)
            .scratch_disks
            .is_empty());
    }

    #[test]
    fn endurance_freezes_workers_and_detects_allocation_changes() {
        let mut inventory = Inventory::collect();
        inventory.cpu.logical_cpus = 8;
        let plan = RunPlan::resolve(
            &Registry::builtin(),
            Profile::Endurance,
            Some(vec![ModuleId::new("cpu.mixed").unwrap()]),
            Some(2),
        )
        .unwrap();
        let params = plan.parameters(&Registry::builtin(), None, &inventory);
        assert_eq!(params.threads, 8);
        inventory.cpu.logical_cpus = 2;
        assert_eq!(params.effective_threads(), 8);
        let original = CpuAllocation {
            quota: CpuQuota::Limited(1.75),
            budgets: vec![darcbench_inventory::cpu::CpuBudget {
                quota_us: 175_000,
                period_us: 100_000,
                burst_us: Some(0),
            }],
            affinity: Some(vec![1, 2]),
        };
        let mut now = original.clone();
        assert!(allocation_change(&original, &now).is_none());
        let mut changed = original.clone();
        changed.budgets[0].quota_us *= 5;
        changed.budgets[0].period_us *= 5;
        assert!(allocation_change(&original, &changed)
            .unwrap()
            .message
            .contains("period"));
        let mut burst = original.clone();
        burst.budgets[0].burst_us = Some(10_000);
        assert!(allocation_change(&original, &burst)
            .unwrap()
            .message
            .contains("burst"));
        now.quota = CpuQuota::Limited(1.25);
        assert!(allocation_change(&original, &now)
            .unwrap()
            .message
            .contains("1.25 CPUs"));
        now.quota = CpuQuota::NoVisibleLimit;
        now.budgets.clear();
        assert!(allocation_change(&original, &now).is_some());
        assert!(allocation_change(&now, &now).is_none());
        let unlimited = now.clone();
        now.quota = CpuQuota::Unresolved;
        assert!(allocation_change(&unlimited, &now)
            .unwrap()
            .message
            .contains("could not be established"));
        assert!(allocation_change(&now, &now).is_some());
        now = original.clone();
        now.affinity = None;
        assert!(allocation_change(&original, &now).is_some());
        now.affinity = Some(vec![3, 4]);
        assert!(allocation_change(&original, &now)
            .unwrap()
            .message
            .contains("affinity"));
    }

    #[test]
    fn a_single_pass_keeps_measurements_and_warns_on_either_coordinator_read() {
        let initial = CpuAllocation {
            quota: CpuQuota::NoVisibleLimit,
            budgets: vec![],
            affinity: Some(vec![0, 1]),
        };
        let moved = CpuAllocation {
            affinity: Some(vec![1, 2]),
            ..initial.clone()
        };
        for (before, after) in [
            (&initial, &moved),
            (&moved, &initial),
            (&moved, &moved),
            (&initial, &initial),
        ] {
            let reporter = RunReporter {
                handle: RunHandle::new(RunId::try_new().unwrap(), Profile::Custom, vec![], None),
                module: ModuleId::new("cpu.mixed").unwrap(),
            };
            let mut readings = [before.clone(), after.clone()].into_iter();
            reporter.handle.begin_module(reporter.module.clone(), false);
            let output = reporter
                .run_on_coordinator(
                    &initial,
                    || readings.next().unwrap(),
                    || {
                        Ok(ModuleOutput {
                            context: serde_json::from_value(serde_json::json!({"retained":true}))
                                .unwrap(),
                            metrics: vec![],
                            warnings: vec![],
                        })
                    },
                )
                .unwrap();
            assert!(readings.next().is_none());
            assert_eq!(output.context["retained"], true);
            assert!(!reporter.is_cancelled());
            let warnings = reporter.handle.finish_module();
            if before == &initial && after == &initial {
                assert!(warnings.is_empty());
            } else {
                assert_eq!(warnings.len(), 1);
                let warning = &warnings[0];
                assert_eq!(warning.code, WarningCode::ValidationFailed);
                assert!(warning.message.contains("affinity"));
                assert!(!warning.message.contains("Endurance"));
            }
        }
    }

    #[test]
    fn coordinator_placement_stops_before_launch_and_keeps_work_on_a_late_change() {
        let make = || RunReporter {
            handle: watchdog_handle(),
            module: ModuleId::new("cpu.mixed").unwrap(),
        };
        let original = CpuAllocation {
            quota: CpuQuota::NoVisibleLimit,
            budgets: vec![],
            affinity: Some(vec![0, 1]),
        };
        let moved = CpuAllocation {
            affinity: Some(vec![0]),
            ..original.clone()
        };
        let early = make();
        let result = early.run_on_coordinator(&original, || moved.clone(), || unreachable!());
        assert!(matches!(result, Err(ModuleError::Cancelled)));
        assert!(early.is_cancelled());

        let measured = || {
            Ok(ModuleOutput {
                context: serde_json::from_value(serde_json::json!({"retained":true})).unwrap(),
                metrics: vec![],
                warnings: vec![],
            })
        };
        let mut reads = [original.clone(), moved].into_iter();
        let late = make();
        let output = late
            .run_on_coordinator(&original, || reads.next().unwrap(), measured)
            .unwrap();
        assert!(late.is_cancelled());
        assert_eq!(output.context["retained"], true);
        assert_eq!(
            late.handle.finish_module()[0].code,
            WarningCode::ValidationFailed
        );
        assert!(late
            .handle
            .stopped_because
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .contains("coordinator"));
    }

    #[test]
    fn sampled_budget_changes_survive_restoration_without_crossing_module_boundaries() {
        let handle = RunHandle::new(RunId::try_new().unwrap(), Profile::Custom, vec![], None);
        let cpu = ModuleId::new("cpu.mixed").unwrap();
        let mem = ModuleId::new("memory.bandwidth").unwrap();
        let initial = CpuAllocation {
            quota: CpuQuota::Limited(2.0),
            budgets: vec![CpuBudget {
                quota_us: 200_000,
                period_us: 100_000,
                burst_us: Some(0),
            }],
            affinity: Some(vec![0, 1]),
        };
        let moved = CpuBudget {
            quota_us: 1_000_000,
            period_us: 500_000,
            burst_us: Some(0),
        };
        let warning = quota_change(&initial, initial.quota, &[moved]).unwrap();
        let reporter = RunReporter {
            handle: handle.clone(),
            module: cpu.clone(),
        };
        handle.begin_module(cpu.clone(), false);
        let started = handle.telemetry_scope();
        reporter
            .run_on_coordinator(
                &initial,
                || initial.clone(),
                || {
                    for _ in 0..4 {
                        handle.sampled_quota(&started, warning.clone());
                    }
                    handle.note_contention(&Warning {
                        code: WarningCode::ExternalLoad,
                        message: "Concurrent residual load".into(),
                        metric_key: None,
                    });
                    Ok(ModuleOutput {
                        metrics: vec![],
                        warnings: vec![],
                        context: Default::default(),
                    })
                },
            )
            .unwrap();
        let observed = handle.finish_module();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].code, WarningCode::ExternalLoad);
        assert_eq!(observed[1], warning);
        handle.sampled_quota(&started, warning.clone());
        let between = handle.telemetry_scope();
        handle.begin_module(mem.clone(), false);
        handle.sampled_quota(&between, warning.clone());
        handle.sampled_quota(&started, warning);
        assert!(handle.finish_module().is_empty());
        let events = handle.events_since(None).unwrap();
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0].event, Event::ModuleWarning(w) if w.module == cpu && w.warning.message.contains("period"))
        );
        assert!(!handle.is_cancelled());
    }

    #[test]
    fn memory_growth_reserve_is_proportional_and_does_not_resize_or_relax_the_live_cap() {
        let mib = 1 << 20;
        let available = 4096 * mib;
        let evidence = 2_981_888;
        let facts = MachineFacts {
            last_level_cache_bytes: Some(128 * mib),
            l2_cache_bytes: Some(mib),
            available_bytes: Some(memory_planning_bytes(available, evidence)),
            evidence_reserve_bytes: evidence,
            ..MachineFacts::default()
        };
        let plan = darcbench_modules::memory_bandwidth::Plan::for_machine(&facts, 1);
        assert_eq!(plan.peak_alloc_bytes, 960 * mib);
        assert_eq!(memory_planning_bytes(32 * mib, evidence) / 4, 7_643_136);
        assert_eq!(memory_planning_bytes(evidence - 1, evidence), 0);
        let reporter = RunReporter {
            handle: RunHandle::new(RunId::try_new().unwrap(), Profile::Custom, vec![], None),
            module: ModuleId::new("memory.bandwidth").unwrap(),
        };
        let peak = plan.peak_alloc_bytes;
        reporter
            .check_live_memory(peak, available - 128 * mib)
            .unwrap();
        reporter.check_live_memory(peak, peak * 4).unwrap();
        assert!(!reporter.handle.is_cancelled());
        assert!(reporter.check_live_memory(peak, peak * 4 - 1).is_err());
        assert!(reporter.handle.is_cancelled());
        assert!(reporter.check_live_memory(peak, 0).is_err());
        // A cast to f64 before dividing would round up to a passing limit.
        assert!(reporter.check_live_memory(1 << 52, (1 << 54) - 1).is_err());
    }

    #[test]
    fn later_cycles_stop_on_lost_headroom_without_resizing_the_workload() {
        assert_eq!(memory_planning_bytes(128 << 20, 0), 120 << 20);
        assert_eq!(memory_planning_bytes(1 << 30, 0), 960 << 20);
        for (id, peak) in [
            ("memory.bandwidth", 25),
            ("cpu.mixed", 60),
            ("node.runtime", 60),
        ] {
            let handle = RunHandle::new(RunId::try_new().unwrap(), Profile::Custom, vec![], None);
            let reporter = RunReporter {
                handle: handle.clone(),
                module: ModuleId::new(id).unwrap(),
            };
            reporter.check_live_memory(peak, 100).unwrap();
            assert!(!handle.is_cancelled());
            assert!(reporter.check_live_memory(peak, 99).is_err());
            assert!(handle.is_cancelled());
            reporter.request_stop("another cleanup event");
            let reason = handle.stopped_because.read().unwrap().clone().unwrap();
            assert!(reason.contains(id) && reason.contains("99 bytes"));
            assert!(reporter.check_live_memory(1, 0).is_err());
        }
    }

    async fn finalise_rejected_run(manager: &RunManager) -> Arc<RunHandle> {
        rejected_run_with_delivery(manager, EventDelivery::Live).await
    }

    async fn rejected_run_with_delivery(
        manager: &RunManager,
        delivery: EventDelivery,
    ) -> Arc<RunHandle> {
        let handle = RunHandle::with_delivery(
            RunId::try_new().unwrap(),
            Profile::Custom,
            vec![],
            None,
            delivery,
        );
        handle.emit(Event::RunCreated(RunCreated {
            profile: handle.profile,
            modules: handle.modules.clone(),
            agent_version: AGENT_VERSION.into(),
            scoring_model: manager.model.version.clone(),
            environment_digest: "test".into(),
        }));
        // Exercise both successful publication and failed persistence with
        // multiple sealed blocks, a partial line and an uncompressed suffix.
        let large = matches!(delivery, EventDelivery::LogOnly);
        handle.emit(Event::PreflightStarted(PreflightStarted {
            checks: vec![if large {
                "x".repeat(524_288)
            } else {
                "modules.selected".into()
            }],
        }));
        if large {
            let mut record = handle.record.lock().unwrap();
            record.ndjson.seal();
            assert!((record.ndjson.retained_bytes() as u64) < record.ndjson.len());
        }
        handle.emit(Event::PreflightCompleted(
            darcbench_protocol::events::PreflightCompleted {
                risk: darcbench_protocol::events::RiskClass::Unsupported,
                passed: false,
                findings: vec![],
                estimated_duration_s: 0,
                estimated_bytes_written: 0,
                estimated_network_bytes: 0,
                estimated_peak_memory_bytes: 0,
                estimated_write_volume_bytes: 0,
            },
        ));
        manager
            .finalise(
                &handle,
                Profile::Deep,
                Inventory::collect(),
                "test".into(),
                RunState::Failed,
                Vec::new(),
            )
            .await;
        handle
    }

    #[tokio::test]
    async fn log_only_commit_persists_both_terminal_events_without_a_replay_copy() {
        let manager = manager();
        let handle = rejected_run_with_delivery(&manager, EventDelivery::LogOnly).await;
        let bundle = handle.bundle().unwrap();
        assert!(std::ptr::eq(bundle, handle.bundle().unwrap()));
        assert_eq!(bundle, &manager.stored_bundle(&handle.id).unwrap());
        bundle.verify_signature().unwrap();
        let events = manager.stored_events(&handle.id, None).unwrap();
        assert_eq!(events.len() as u64, bundle.run.event_count + 2);
        assert!(matches!(
            events[events.len() - 2].event,
            Event::ReportGenerated(_)
        ));
        assert!(events.last().unwrap().event.is_stream_terminal());
        assert_eq!(handle.last_seq() + 1, events.len() as u64);
        assert_eq!(handle.summary().finished_at, Some(bundle.run.finished_at));
        let record = handle.record.lock().unwrap();
        assert_eq!(record.ndjson.retained_bytes(), 0);
        assert_eq!(record.digest_so_far(), bundle.run.events_digest);
        assert!(handle.events_since(None).is_none());
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[tokio::test]
    async fn log_only_failed_save_keeps_the_record_and_never_claims_publication() {
        let manager = manager();
        // A regular file in place of the runs directory forces a save error.
        let runs = manager.state_dir.join("runs");
        if runs.is_dir() {
            std::fs::remove_dir(&runs).unwrap();
        }
        crate::artifacts::write_new(&runs, b"sentinel").unwrap();
        let handle = rejected_run_with_delivery(&manager, EventDelivery::LogOnly).await;
        assert_eq!(handle.state(), RunState::Failed);
        assert!(handle.published.get().is_none());
        assert_eq!(std::fs::read(runs).unwrap(), b"sentinel");
        let bundle = handle.bundle().unwrap();
        bundle.verify_signature().unwrap();
        let record = handle.record.lock().unwrap();
        let events: Vec<Envelope> = record
            .ndjson
            .restored()
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(events.len() as u64, bundle.run.event_count + 1);
        assert!(events
            .iter()
            .enumerate()
            .all(|(n, e)| e.seq == n as u64 && !matches!(e.event, Event::ReportGenerated(_))));
        assert!(
            matches!(&events.last().unwrap().event, Event::RunCompleted(e) if e.state==RunState::Failed)
        );
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[tokio::test]
    async fn a_visible_run_keeps_one_signature_if_parent_sync_fails() {
        let manager = manager();
        manager.fail_runs_sync.store(true, Ordering::Relaxed);
        let handle = finalise_rejected_run(&manager).await;
        let saved = manager.stored_bundle(&handle.id).unwrap();
        let live = handle.bundle().unwrap();
        live.verify_signature().unwrap();
        assert_eq!(live.digest().unwrap(), saved.digest().unwrap());
        assert_eq!(live.signature, saved.signature);
        assert_eq!(handle.state(), saved.run.state);
        assert!(handle.summary().durability_unconfirmed);
        assert_eq!(
            serde_json::to_value(handle.summary()).unwrap()["durability_unconfirmed"],
            true
        );
        let events = manager.stored_events(&handle.id, None).unwrap();
        assert_eq!(handle.events_since(None).unwrap(), events);
        assert_eq!(manager.index().count().unwrap(), 1);
        let restarted = RunManager::new(manager.state_dir.clone(), manager.key.clone());
        restarted.reconcile_index();
        assert_eq!(restarted.index().count().unwrap(), 1);
        assert_eq!(
            restarted.stored_bundle(&handle.id).unwrap().signature,
            saved.signature
        );
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[tokio::test]
    async fn stored_replay_resumes_from_a_checked_file() {
        let manager = manager();
        let handle = finalise_rejected_run(&manager).await;
        let events = handle.events_since(None).unwrap();
        let last = events.last().unwrap().seq;
        let resume = |after| manager.stored_events(&handle.id, Some(after));
        assert_eq!(resume(last - 1).unwrap(), events[events.len() - 1..]);
        assert!(resume(last).unwrap().is_empty());

        // A link to the same valid bytes must still fail the state directory
        // checks, even when there are no events left to return.
        let path = manager.run_dir(&handle.id).join("events.ndjson");
        let other = path.with_extension("saved");
        std::fs::hard_link(&path, &other).unwrap();
        assert!(resume(last).is_none());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(resume(last).is_none());
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[tokio::test]
    async fn committed_events_must_be_gapless_and_match_the_signed_prefix() {
        let manager = manager();
        let handle = finalise_rejected_run(&manager).await;
        assert!(!handle.durability_unconfirmed());
        assert!(serde_json::to_value(handle.summary())
            .unwrap()
            .get("durability_unconfirmed")
            .is_none());
        let events = manager
            .stored_events(&handle.id, None)
            .expect("valid recorded failure");
        assert_eq!(handle.events_since(None).unwrap(), events);
        assert_eq!(handle.record.lock().unwrap().ndjson.retained_bytes(), 0);
        let bundle = manager.stored_bundle(&handle.id).unwrap();
        let persisted = manager.run_dir(&handle.id).join("bundle.json");
        assert_eq!(
            bundle.pretty_json_len().unwrap(),
            std::fs::metadata(&persisted).unwrap().len()
        );
        assert_eq!(
            std::fs::read(persisted).unwrap(),
            serde_json::to_vec_pretty(&bundle).unwrap()
        );
        assert_eq!(bundle.run.workload_profile, Some(Profile::Deep));
        assert_eq!(bundle.run.event_count + 2, events.len() as u64);
        let path = manager.run_dir(&handle.id).join("events.ndjson");
        for field in [
            "mono_ms",
            "seq",
            "final_seq",
            "duration",
            "bytes",
            "formats",
            "counts",
        ] {
            let mut altered = events.clone();
            match field {
                "mono_ms" => altered[0].mono_ms += 1,
                "seq" => altered[1].seq += 1,
                "bytes" | "formats" => {
                    if let Event::ReportGenerated(report) =
                        &mut altered[bundle.run.event_count as usize].event
                    {
                        if field == "bytes" {
                            report.bytes += 1;
                        } else {
                            report.formats.clear();
                        }
                    }
                }
                _ => {
                    let last = altered.last_mut().unwrap();
                    if let Event::RunCompleted(end) = &mut last.event {
                        match field {
                            "duration" => {
                                end.duration_ms += 1;
                                last.mono_ms += 1;
                            }
                            "counts" => end.modules_failed += 1,
                            _ => end.final_seq += 1,
                        }
                    }
                }
            }
            let log = altered
                .iter()
                .map(|event| serde_json::to_string(event).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&path, log).unwrap();
            assert!(
                manager.stored_events(&handle.id, None).is_none(),
                "changed {field}"
            );
            assert!(
                manager.stored_events(&handle.id, Some(u64::MAX)).is_none(),
                "changed {field} before the cursor"
            );
        }
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[test]
    fn endurance_reserves_a_full_storage_pass_and_only_refunds_known_writes() {
        let mut budget = StorageBudget {
            remaining: 200,
            per_pass: 100,
        };
        for _ in 0..3 {
            assert!(budget.reserve());
            budget.settle(Some(100), Some(50));
        }
        assert!(!budget.reserve());
        assert_eq!(budget.remaining, 50);
        for (declared, written) in [
            (None, None),
            (Some(100), None),
            (Some(100), Some(0)),
            (Some(99), Some(1)),
            (Some(100), Some(101)),
        ] {
            let mut budget = StorageBudget {
                remaining: 100,
                per_pass: 100,
            };
            assert!(budget.reserve());
            budget.settle(declared, written);
            assert!(!budget.reserve());
        }
    }

    #[test]
    fn plan_local_preset_keeps_standard_sampling_and_never_accepts_egress() {
        let registry = Registry::builtin();
        for name in ["standard-local", "standard_local"] {
            let choice = name.parse::<PlanProfile>().unwrap();
            let plan = RunPlan::from_selection(&registry, choice, None, None).unwrap();
            assert_eq!(
                plan.modules
                    .iter()
                    .map(ModuleId::as_str)
                    .collect::<Vec<_>>(),
                STANDARD_LOCAL_MODULES
            );
            assert_eq!(plan.workload, Profile::Standard);
            assert_eq!(plan.profile, Profile::Custom);
            let params = ModuleParams::for_profile(plan.workload);
            assert!(params.adaptive_cpu_memory);
            assert_eq!(params.measured_reps, 7);
            for id in &plan.modules {
                assert_eq!(registry.get(id).unwrap().manifest().max_network_bytes, 0);
            }
            let network = Some(vec![ModuleId::new("network.transfer").unwrap()]);
            assert!(RunPlan::from_selection(&registry, choice, network, None).is_err());
            assert!(RunPlan::from_selection(&registry, choice, None, Some(2)).is_err());
        }
        assert!(RunPlan::resolve(&registry, Profile::Custom, None, None).is_err());
        for name in ["network.transfer", "storage.mixed", "database.oltp"] {
            assert!(RunPlan::resolve(
                &registry,
                Profile::ReadOnly,
                Some(vec![ModuleId::new(name).unwrap()]),
                None
            )
            .is_err());
        }
    }

    #[test]
    fn plan_rejects_duplicate_and_non_cycling_work_before_execution() {
        let registry = Registry::builtin();
        let network = ModuleId::new("network.transfer").unwrap();
        for duration in [None, Some(ENDURANCE_MIN_MINUTES)] {
            for name in [
                "network.transfer",
                "web.static",
                "database.oltp",
                "deployment.container",
            ] {
                let ids = vec![ModuleId::new(name).unwrap()];
                assert!(matches!(
                    RunPlan::resolve(&registry, Profile::Endurance, Some(ids), duration),
                    Err(RunError::InvalidPlan {
                        code: "module_not_cycle_safe",
                        ..
                    })
                ));
            }
        }
        for workload in [Profile::Quick, Profile::Standard, Profile::Custom] {
            assert!(matches!(
                RunPlan::resolve(&registry, workload, Some(vec![network.clone(); 2]), None),
                Err(RunError::InvalidPlan {
                    code: "duplicate_module",
                    ..
                })
            ));
            assert!(matches!(
                RunPlan::resolve(&registry, workload, one_module(), Some(2)),
                Err(RunError::InvalidPlan {
                    code: "duration_not_supported",
                    ..
                })
            ));
        }
        for duration in [
            0,
            ENDURANCE_MIN_MINUTES - 1,
            ENDURANCE_MAX_MINUTES + 1,
            u32::MAX,
        ] {
            assert!(matches!(
                RunPlan::resolve(&registry, Profile::Endurance, one_module(), Some(duration)),
                Err(RunError::InvalidPlan {
                    code: "invalid_duration",
                    ..
                })
            ));
        }
    }

    #[test]
    fn plan_keeps_the_requested_workload_when_publishing_a_custom_result() {
        let registry = Registry::builtin();
        for duration in [
            None,
            Some(ENDURANCE_MIN_MINUTES),
            Some(ENDURANCE_MAX_MINUTES),
        ] {
            let plan =
                RunPlan::resolve(&registry, Profile::Endurance, one_module(), duration).unwrap();
            assert_eq!(plan.profile, Profile::Custom);
            assert_eq!(plan.workload, Profile::Endurance);
            let minutes = duration.unwrap_or(darcbench_protocol::ENDURANCE_DEFAULT_MINUTES);
            assert_eq!(
                plan.cycle_target,
                Some(Duration::from_secs(u64::from(minutes) * 60))
            );
        }
        let plan = RunPlan::resolve(&registry, Profile::Deep, one_module(), None).unwrap();
        assert_eq!(plan.profile, Profile::Custom);
        assert!(ModuleParams::for_profile(plan.workload).adaptive_cpu_memory);
        assert_eq!(plan.cycle_target, None);
        let plan = RunPlan::resolve(&registry, Profile::Endurance, None, None).unwrap();
        assert_eq!(plan.profile, Profile::Endurance);
    }

    /// The profile's module set is asserted without running it.
    ///
    /// Running every registered module here would make the unit suite scale
    /// with the module catalogue, and it does so at debug-build speed:
    /// `memory.bandwidth` sizes its working set from the real machine, so an
    /// unoptimised full quick run took over eight minutes on a four-core host.
    /// `scripts/e2e.sh` runs the real profile end to end against a release
    /// build, which is where a full-profile check belongs - and where the
    /// numbers it produces are meaningful, since a debug bundle is never
    /// comparable anyway.
    #[test]
    fn the_quick_profile_resolves_to_every_implemented_module() {
        let manager = manager();
        let modules: Vec<String> = manager
            .registry()
            .modules_for_profile(Profile::Quick)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            modules,
            vec!["cpu.mixed", "memory.bandwidth", "storage.mixed"],
            "cheapest and least invasive first: compute, then memory, then the module that writes"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_quick_cpu_subset_produces_a_signed_custom_bundle() {
        let manager = manager();
        let handle = manager
            .run_to_completion(Profile::Quick, one_module(), None)
            .await
            .expect("run should start");

        assert_eq!(handle.state(), RunState::Completed);

        let bundle = handle.bundle().expect("bundle");
        assert_eq!(bundle.modules.len(), 1);
        assert_eq!(bundle.modules[0].metrics.len(), 10, "cpu.mixed");
        bundle
            .verify_signature()
            .expect("the bundle must be signed and verifiable");
        assert!(bundle.run.comparability_not_recorded.is_empty());
        assert!(
            darcbench_report::bundle::verified_comparability_record(&bundle.modules[0])
                .expect("valid comparability record")
                .is_some()
        );

        // Compute score exists; total is not standard because only one
        // category was measured.
        assert!(bundle
            .scores
            .category(darcbench_scoring::CategoryKey::Compute)
            .is_some());
        assert!(!bundle.scores.total_is_standard);
        assert!(
            bundle.scores.uncalibrated,
            "the shipped model is not calibrated"
        );
        assert_eq!(bundle.run.profile, Profile::Custom);
        assert_eq!(bundle.run.workload_profile, Some(Profile::Quick));
        assert_eq!(bundle.verdict.state, ResultState::Custom);
        assert!(!bundle.verdict.state.is_rankable());

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    /// Returns metrics measured earlier, in place of measuring anything.
    struct Recorded {
        manifest: darcbench_modules::ModuleManifest,
        output: darcbench_modules::ModuleOutput,
    }

    impl darcbench_modules::BenchmarkModule for Recorded {
        fn manifest(&self) -> &darcbench_modules::ModuleManifest {
            &self.manifest
        }
        fn estimated_duration_s(&self, _: &ModuleParams) -> u64 {
            1
        }
        fn run(
            &self,
            _: &ModuleParams,
            _: &dyn darcbench_modules::ModuleReporter,
        ) -> Result<darcbench_modules::ModuleOutput, darcbench_modules::ModuleError> {
            Ok(self.output.clone())
        }
    }

    /// A manager whose only module repeats a published result. It applies no
    /// load, so these runs are safe to force past the preflight.
    fn recorded_manager(id: &str, storage_budget: Option<StorageBudget>) -> Arc<RunManager> {
        let bundle: Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        let id = ModuleId::new(id).unwrap();
        let result = bundle.modules.into_iter().find(|m| m.module.id == id);
        let module = Recorded {
            manifest: Registry::builtin().get(&id).unwrap().manifest().clone(),
            output: darcbench_modules::ModuleOutput {
                metrics: result.unwrap().metrics,
                warnings: vec![],
                context: Default::default(),
            },
        };
        let mut manager = Arc::into_inner(manager()).unwrap();
        manager.registry =
            Registry::of([Arc::new(module) as Arc<dyn darcbench_modules::BenchmarkModule>]);
        manager.storage_budget = std::sync::Mutex::new(storage_budget);
        Arc::new(manager)
    }

    #[tokio::test]
    async fn require_all_signs_a_refusal_before_the_first_module_even_when_forced() {
        // A loopback service on an arbitrary port is enough to refuse admission.
        // The registry replays recorded data should admission ever regress.
        let _listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let manager = recorded_manager("cpu.mixed", None);
        let mut plan =
            RunPlan::resolve(manager.registry(), Profile::Quick, one_module(), None).unwrap();
        plan.require_all = true;
        let handle = manager.start(plan, true).unwrap();
        handle.wait_for_terminal().await;
        assert_eq!(handle.state(), RunState::Failed);
        let bundle = manager.stored_bundle(&handle.id).unwrap();
        bundle.verify_signature().unwrap();
        assert!(bundle.modules.is_empty());
        let events = manager.stored_events(&handle.id, None).unwrap();
        assert!(events.iter().any(|e| matches!(&e.event, Event::PreflightCompleted(p)
            if !p.passed && p.findings.iter().any(|f| f.blocking && f.check == "system.require_idle")
        )));
        assert!(!events.iter().any(|e| e.kind().starts_with("module.")));
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    /// A fast disk reaches the write allowance long before the clock. Two
    /// complete cycles are still a result. One cycle cannot show retention.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_exhausted_write_budget_keeps_a_run_that_can_be_compared() {
        for (passes, state) in [
            (MIN_ENDURANCE_CYCLES, RunState::Completed),
            (MIN_ENDURANCE_CYCLES - 1, RunState::Failed),
        ] {
            let storage = "storage.mixed";
            let manager = recorded_manager(
                storage,
                Some(StorageBudget {
                    remaining: u64::from(passes),
                    per_pass: 1,
                }),
            );
            let plan = RunPlan::resolve(
                manager.registry(),
                Profile::Endurance,
                Some(vec![ModuleId::new(storage).unwrap()]),
                Some(ENDURANCE_MIN_MINUTES),
            )
            .unwrap();
            let handle = manager.start(plan, true).expect("run should start");
            handle.wait_for_terminal().await;
            let bundle = handle.bundle().expect("bundle");
            assert_eq!(handle.state(), state, "after {passes} pass(es)");
            assert_eq!(bundle.modules.len(), passes as usize);
            assert_eq!(
                bundle.run.stopped_because.as_deref(),
                Some(darcbench_report::bundle::WRITE_ALLOWANCE_SPENT)
            );
            // The verifier has to accept the early end. It still rejects the
            // recorded metrics, which belong to an older workload version.
            let checked = darcbench_report::verify_offline(bundle);
            assert_ne!(checked.evidence.unwrap_err().field, "run.duration_ms");
            assert_eq!(
                bundle.scores.sustained.is_some(),
                state == RunState::Completed
            );
            let _ = std::fs::remove_dir_all(&manager.state_dir);
        }
    }

    /// The endurance profile is the only one that repeats, and repeating is the
    /// entire mechanism: a decline that takes forty minutes to appear cannot be
    /// seen by measuring harder for three.
    ///
    /// Run with the shortest permitted target against one cheap module, so the
    /// test exercises the cycle loop, the cycle tagging and the retention
    /// computation without spending an hour. The minimum-cycles rule is what
    /// makes that possible: the run completes two cycles even though the target
    /// elapses during the first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cycling_run_repeats_its_modules_and_measures_what_it_retained() {
        let manager = manager();
        let handle = manager
            .run_to_completion(
                Profile::Endurance,
                one_module(),
                Some(ENDURANCE_MIN_MINUTES),
            )
            .await
            .expect("run should start");

        let bundle = handle.bundle().expect("bundle");
        assert_eq!(
            handle.state(),
            RunState::Completed,
            "stopped after {} ms with {} attempts, reason {:?}",
            bundle.run.duration_ms,
            bundle.modules.len(),
            bundle.run.stopped_because
        );
        assert!(
            bundle.modules.len() >= MIN_ENDURANCE_CYCLES as usize,
            "a cycling run must complete at least {MIN_ENDURANCE_CYCLES} cycles, got {}",
            bundle.modules.len()
        );
        let cycles: Vec<u32> = bundle.modules.iter().map(|m| m.cycle).collect();
        assert_eq!(
            cycles,
            (0..bundle.modules.len() as u32).collect::<Vec<_>>(),
            "cycles must be tagged in order; without the tag the same module id \
             appears repeatedly with no way to compare the passes"
        );

        let sustained = bundle
            .scores
            .sustained
            .as_ref()
            .expect("a cycling run must report what it retained");
        assert_eq!(sustained.cycles, bundle.modules.len());
        assert_eq!(
            sustained.scored_cycle,
            bundle.modules.len() as u32 - 1,
            "the published figures are the sustained ones, not the opening burst"
        );
        assert!(
            sustained.retention > 0.0 && sustained.retention.is_finite(),
            "got {}",
            sustained.retention
        );
        assert!(!sustained.by_metric.is_empty());

        let diagnosis = bundle
            .sustained_diagnosis
            .as_ref()
            .expect("a cycling run must explain its retention, including when nothing went wrong");
        assert!(!diagnosis.explanation.is_empty());
        let windows = &bundle.telemetry.cycle_windows;
        assert_eq!(windows.len(), cycles.len());
        let mut end = 0;
        for (cycle, window) in cycles.iter().zip(windows) {
            assert_eq!(*cycle, window.cycle);
            assert!(end <= window.start && window.start <= window.end);
            assert!(window.end <= bundle.telemetry.samples);
            end = window.end;
        }
        let history = manager
            .stored_events(&handle.id, None)
            .expect("signed event stream");
        let projections: Vec<_> = history
            .iter()
            .filter_map(|e| match &e.event {
                Event::ScoreProvisional(score) => Some(score),
                _ => None,
            })
            .collect();
        assert_eq!(projections.len(), bundle.modules.len());
        for (i, score) in projections.into_iter().enumerate() {
            let expected = manager
                .model()
                .score_run(bundle.run.profile, &bundle.modules[..=i]);
            assert_eq!(score, &expected.to_event(true));
        }
        let ticks = history
            .iter()
            .filter(|event| matches!(event.event, Event::ModuleTelemetry(_)))
            .count();
        assert_eq!(ticks, bundle.telemetry.samples);
        assert_eq!(handle.summary().progress, 1.0);
        assert!(handle.telemetry.lock().unwrap().is_empty());
        let attempts = handle.results.lock().unwrap();
        assert!(attempts.scoring_view().is_empty());
        assert_eq!(attempts.restore_bytes(), 0);
        drop(attempts);
        assert_eq!(handle.record.lock().unwrap().ndjson.retained_bytes(), 0);
        assert_eq!(&manager.stored_bundle(&handle.id).unwrap(), bundle);

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    /// Every other profile runs once, and must be completely unaffected by the
    /// machinery above.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_non_cycling_run_stays_a_single_pass_with_no_retention_claim() {
        let manager = manager();
        let handle = manager
            .run_to_completion(Profile::Quick, one_module(), None)
            .await
            .expect("run should start");

        let bundle = handle.bundle().expect("bundle");
        assert_eq!(bundle.modules.len(), 1);
        assert_eq!(bundle.modules[0].cycle, 0);
        assert!(
            bundle.scores.sustained.is_none(),
            "a run that was never given time to decline has not shown that it would not"
        );
        assert!(bundle.sustained_diagnosis.is_none());
        assert!(bundle.telemetry.cycle_windows.is_empty());
        assert!(bundle.run.stopped_because.is_none());

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    #[test]
    fn the_runtime_watchdog_reports_the_observed_deadline_without_diagnosing_a_stall() {
        let mut handle = RunHandle::new(
            RunId::try_new().unwrap(),
            Profile::Endurance,
            vec![],
            Some(Duration::from_secs(120)),
        );
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let sample = TelemetrySnapshot::default();
        assert!(watchdog.check(&handle, &sample).is_none());
        Arc::get_mut(&mut handle).unwrap().started = Instant::now() - Duration::from_secs(241);
        let Some(WatchdogVerdict::Abort(warning)) = watchdog.check(&handle, &sample) else {
            panic!("a slow but advancing cycle still has a hard deadline");
        };
        assert!(warning.message.contains("240 second time limit"));
        assert!(!warning.message.contains("stopped making progress"));
    }

    /// The watchdog's runtime ceiling must sit above what was asked for, or an
    /// ordinary cycle overshoot would be killed as a hang.
    #[test]
    fn the_runtime_ceiling_leaves_room_for_an_ordinary_overshoot() {
        let handle = RunHandle::new(
            RunId::try_new().expect("id"),
            Profile::Endurance,
            vec![],
            Some(Duration::from_secs(3600)),
        );
        let ceiling = hard_runtime_ceiling(&handle);
        assert!(
            ceiling > Duration::from_secs(3600),
            "a run may overshoot its last cycle boundary without being killed for it"
        );
        assert!(
            ceiling <= Duration::from_secs(u64::from(ENDURANCE_MAX_MINUTES) * 60 + 3600),
            "and it may never exceed the absolute ceiling"
        );
    }

    #[test]
    fn cancellation_is_one_way_for_all_workers_and_preserves_the_first_stop_reason() {
        let handle = watchdog_handle();
        let (ready, workers) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let ready = ready.clone();
                let handle = &handle;
                scope.spawn(move || {
                    assert!(!handle.is_cancelled());
                    ready.send(()).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !handle.is_cancelled() {
                        assert!(Instant::now() < deadline, "worker missed cancellation");
                        std::thread::yield_now();
                    }
                    assert_eq!(
                        handle.stopped_because.read().unwrap().as_deref(),
                        Some("first")
                    );
                    assert!(handle.is_cancelled());
                });
            }
            drop(ready);
            for _ in 0..4 {
                workers.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            handle.stop_with_reason("first");
            handle.stop_with_reason("later");
            handle.cancel();
        });
        assert!(handle.is_cancelled());
        let operator = watchdog_handle();
        operator.cancel();
        operator.cancel();
        assert!(operator.is_cancelled());
        assert!(operator.stopped_because.read().unwrap().is_none());
    }

    #[test]
    fn a_critical_baseline_stops_before_the_first_module_and_preserves_the_reading() {
        let quiet = TelemetrySnapshot {
            cpu_unavailable: true,
            cpu_external_unavailable: true,
            disk_unavailable: true,
            net_unavailable: true,
            cpu_temp_c: Some(86.0),
            cpu_critical_margin_c: Some(2.0),
            ..Default::default()
        };
        let handle = watchdog_handle();
        assert!(Watchdog::for_scope(Scope::BareMetal).observe(&handle, quiet.clone(), None, None));
        assert_eq!(handle.telemetry_count(), 0);
        assert!(!handle.is_cancelled());

        let critical = TelemetrySnapshot {
            cpu_temp_c: Some(88.0),
            cpu_critical_margin_c: Some(0.0),
            ..quiet
        };
        let handle = watchdog_handle();
        assert!(!Watchdog::for_scope(Scope::Container).observe(&handle, critical, None, None));
        assert!(handle.is_cancelled());
        assert!(handle
            .stopped_because
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .contains("critical limit"));
        assert_eq!(handle.telemetry_count(), 1);
        let events = handle.events_since(None).unwrap();
        let Event::ModuleTelemetry(temperature) = &events.last().unwrap().event else {
            panic!("the first observation must be in the signed prefix");
        };
        assert!(temperature.module.is_none());
        assert!(temperature.cpu_unavailable && temperature.cpu_external_unavailable);
        assert!(temperature.disk_unavailable && temperature.net_unavailable);
        assert_eq!(temperature.cpu_critical_margin_c, Some(0.0));
    }

    #[test]
    fn absolute_temperature_counts_the_baseline_exactly_once() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        for tick in 0..THERMAL_ABORT_SAMPLES {
            let hot = TelemetrySnapshot {
                cpu_temp_c: Some(THERMAL_ABORT_C),
                cpu_unavailable: tick == 0,
                cpu_external_unavailable: tick == 0,
                ..Default::default()
            };
            let keep_running = watchdog.observe(
                &handle,
                hot,
                (tick != 0).then(|| handle.telemetry_scope()),
                None,
            );
            assert_eq!(keep_running, tick + 1 < THERMAL_ABORT_SAMPLES);
            assert_eq!(handle.telemetry_count() as u32, tick + 1);
        }
        assert!(handle.is_cancelled());
    }

    #[test]
    fn core_only_watchdog_stops_on_loss_or_a_single_alarm() {
        use darcbench_protocol::events::CoreCoverage;
        let reading = TelemetrySnapshot {
            cpu_temp_c: Some(45.0),
            cpu_critical_margin_c: Some(50.0),
            cpu_core_coverage: Some(CoreCoverage {
                channels: 12,
                ..Default::default()
            }),
            ..Default::default()
        };
        for fault in 0..6 {
            let handle =
                RunHandle::new(RunId::try_new().expect("id"), Profile::Quick, vec![], None);
            let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
            let mut bad = reading.clone();
            match fault {
                0 => bad.cpu_critical_margin_partial = true,
                1 => bad.cpu_temp_c = None,
                2 => bad.cpu_critical_margin_c = Some(5.0),
                3 => bad.cpu_core_coverage.as_mut().unwrap().alarm = true,
                4 => bad.cpu_core_coverage.as_mut().unwrap().at_max = true,
                _ => bad.cpu_temp_c = Some(85.0),
            }
            assert!(watchdog.observe(&handle, reading.clone(), None, None));
            assert!(!watchdog.observe(&handle, bad, Some(handle.telemetry_scope()), None));
            assert_eq!(handle.telemetry_count(), 1);
            assert!(handle.is_cancelled());
        }
    }

    #[test]
    fn a_sensor_at_its_critical_limit_stops_on_the_first_sample() {
        let handle = RunHandle::new(RunId::try_new().expect("id"), Profile::Quick, vec![], None);
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let mut snapshot = TelemetrySnapshot {
            cpu_temp_c: Some(88.0),
            cpu_critical_margin_c: Some(0.1),
            cpu_critical_margin_partial: true,
            ..Default::default()
        };
        assert!(watchdog.check(&handle, &snapshot).is_none());
        snapshot.cpu_critical_margin_c = Some(0.0);
        assert!(matches!(
            watchdog.check(&handle, &snapshot),
            Some(WatchdogVerdict::Abort(_))
        ));
    }

    /// The fallback guard must not fire on a spike, and must not fire at the
    /// temperature where a healthy machine throttles - throttling is the
    /// measurement, not a fault.
    #[test]
    fn the_thermal_guard_needs_a_sustained_condition_not_a_spike() {
        let handle = RunHandle::new(
            RunId::try_new().expect("id"),
            Profile::Endurance,
            vec![],
            Some(Duration::from_secs(3600)),
        );
        let hot = |c: f64| TelemetrySnapshot {
            cpu_temp_c: Some(c),
            ..Default::default()
        };

        // A machine throttling hard at 95 C is working as designed.
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        for _ in 0..(THERMAL_ABORT_SAMPLES * 4) {
            assert!(
                watchdog.check(&handle, &hot(95.0)).is_none(),
                "throttling is the finding this profile exists to record"
            );
        }

        // A single spike past the threshold is not a condition.
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        assert!(watchdog.check(&handle, &hot(101.0)).is_none());
        assert_eq!(watchdog.consecutive_hot, 1);
        // ...and anything cooler resets the tally rather than accumulating.
        assert!(watchdog.check(&handle, &hot(60.0)).is_none());
        assert_eq!(watchdog.consecutive_hot, 0);

        // Sustained, it stops the run and says why.
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let mut fired = None;
        for _ in 0..THERMAL_ABORT_SAMPLES {
            fired = watchdog.check(&handle, &hot(101.0));
        }
        let Some(WatchdogVerdict::Abort(warning)) = fired else {
            panic!("a sustained over-temperature must stop the run")
        };
        assert_eq!(warning.code, WarningCode::ThermalThrottle);
        assert!(warning.message.contains("watchdog"));
    }

    /// A tick nobody could measure must not look like a quiet machine.
    ///
    /// The regression this pins: an unreadable `/proc/stat` used to leave
    /// `cpu_external_busy_pct` at its `Default` 0.0, which fell through to the
    /// `else` arm and cleared both contention tallies. A host dropping every
    /// other sample could then sit far above the ceiling forever without ever
    /// reaching the consecutive count that fires - the guard failing open on
    /// exactly the condition it exists to catch.
    #[test]
    fn an_unmeasured_tick_neither_fires_nor_clears_the_load_ceiling() {
        let handle = watchdog_handle();
        let contended = TelemetrySnapshot {
            cpu_busy_pct: 100.0,
            cpu_external_busy_pct: EXTERNAL_LOAD_ABORT_PCT + 5.0,
            ..Default::default()
        };
        let unmeasured = TelemetrySnapshot {
            cpu_unavailable: true,
            ..Default::default()
        };

        // Interleaved: every second sample is unreadable.
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let mut fired = None;
        for _ in 0..EXTERNAL_LOAD_ABORT_SAMPLES {
            assert!(
                watchdog.check(&handle, &unmeasured).is_none(),
                "an unmeasured tick must never fire the guard by itself"
            );
            fired = watchdog.check(&handle, &contended);
        }
        assert!(
            matches!(fired, Some(WatchdogVerdict::Abort(_))),
            "sustained contention must still stop the run when half the ticks are missing"
        );

        // And on its own it is not evidence of contention either.
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        for _ in 0..(EXTERNAL_LOAD_ABORT_SAMPLES * 2) {
            assert!(watchdog.check(&handle, &unmeasured).is_none());
        }
        assert_eq!(
            watchdog.consecutive_heavily_contended, 0,
            "missing samples must not accumulate towards an abort"
        );
    }

    /// The load ceiling must ignore the load the benchmark itself creates.
    ///
    /// This is the whole difficulty of the guard: a benchmark saturates the
    /// machine on purpose, so any rule written against total CPU use or the
    /// load average would stop every healthy run on its first sample.
    #[test]
    fn the_load_ceiling_ignores_the_benchmarks_own_load() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let saturated = TelemetrySnapshot {
            cpu_busy_pct: 100.0,
            cpu_external_busy_pct: 0.0,
            load1: 64.0,
            ..Default::default()
        };
        for _ in 0..(EXTERNAL_LOAD_ABORT_SAMPLES * 2) {
            assert!(
                watchdog.check(&handle, &saturated).is_none(),
                "a fully loaded machine running only this benchmark is the normal case"
            );
        }
        assert!(handle.take_attempt_warnings().contention.is_none());
    }

    /// Sustained competition degrades the module in flight; a brief spike does
    /// not.
    #[test]
    fn external_load_degrades_only_when_it_is_sustained() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let contended = external(EXTERNAL_LOAD_WARN_PCT + 5.0);

        for _ in 0..(EXTERNAL_LOAD_WARN_SAMPLES - 1) {
            assert!(
                watchdog.check(&handle, &contended).is_none(),
                "a short burst of unrelated work is not a contaminated measurement"
            );
        }
        assert!(
            handle.take_attempt_warnings().contention.is_none(),
            "nothing may be charged to the module before the condition is met"
        );

        let fired = watchdog.check(&handle, &contended);
        let Some(WatchdogVerdict::Degrade(warning)) = fired else {
            panic!("sustained competition must degrade the measurement")
        };
        assert_eq!(warning.code, WarningCode::ExternalLoad);
        assert!(
            warning.code.degrades_result(),
            "a contaminated window cannot be reported as a clean measurement"
        );

        // Announced once, but recorded on every sample, so a stretch that
        // outlasts one module degrades all of them.
        assert!(handle.take_attempt_warnings().contention.is_some());
        for _ in 0..10 {
            assert!(
                watchdog.check(&handle, &contended).is_none(),
                "the operator is told once, not once a second"
            );
        }
        assert!(
            handle.take_attempt_warnings().contention.is_some(),
            "the next module's window is contended too and must be marked"
        );
    }

    /// Enough competition for long enough is a stopping condition, not a
    /// warning: the numbers cannot describe the machine, and the machine is
    /// evidently wanted for something else.
    #[test]
    fn the_load_ceiling_stops_a_run_the_machine_has_been_taken_back_from() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let heavy = external(EXTERNAL_LOAD_ABORT_PCT + 10.0);

        let mut aborted = None;
        for _ in 0..EXTERNAL_LOAD_ABORT_SAMPLES {
            if let Some(WatchdogVerdict::Abort(warning)) = watchdog.check(&handle, &heavy) {
                aborted = Some(warning);
            }
        }
        let warning = aborted.expect("sustained heavy competition must stop the run");
        assert_eq!(warning.code, WarningCode::ExternalLoad);
        assert!(warning.message.contains("ceiling"));

        // One sample below the ceiling clears the tally: a backup window is not
        // a machine that has been reassigned.
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        for i in 0..(EXTERNAL_LOAD_ABORT_SAMPLES * 3) {
            let sample = if i % (EXTERNAL_LOAD_ABORT_SAMPLES - 1) == 0 {
                external(0.0)
            } else {
                heavy.clone()
            };
            assert!(
                !matches!(
                    watchdog.check(&handle, &sample),
                    Some(WatchdogVerdict::Abort(_))
                ),
                "the ceiling is a sustained condition, not a running total"
            );
        }
    }

    /// Inside a container `/proc/stat` usually describes the host, so every
    /// other tenant would read as external load. The guard declares itself
    /// absent rather than firing on evidence it cannot trust.
    #[test]
    fn the_load_ceiling_does_not_run_where_its_evidence_is_untrustworthy() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::Container);
        let heavy = external(90.0);
        for _ in 0..(EXTERNAL_LOAD_ABORT_SAMPLES * 2) {
            assert!(watchdog.check(&handle, &heavy).is_none());
        }
        assert!(handle.take_attempt_warnings().contention.is_none());

        // ...and it does run on a VM, where /proc/stat describes the guest the
        // operator actually rented.
        let mut watchdog = Watchdog::for_scope(Scope::VirtualMachine);
        for _ in 0..EXTERNAL_LOAD_WARN_SAMPLES {
            watchdog.check(&handle, &heavy);
        }
        assert!(handle.take_attempt_warnings().contention.is_some());
    }

    #[test]
    fn a_suspension_between_polls_excludes_even_a_delayed_cpu_interval() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let heavy = external(EXTERNAL_LOAD_ABORT_PCT);
        for _ in 1..EXTERNAL_LOAD_ABORT_SAMPLES {
            watchdog.check(&handle, &heavy);
        }
        assert!(handle.take_attempt_warnings().contention.is_some());
        handle.set_load_ceiling_suspended(true);
        handle.set_load_ceiling_suspended(false);
        let missing = TelemetrySnapshot {
            cpu_unavailable: true,
            cpu_external_unavailable: true,
            ..Default::default()
        };
        assert!(watchdog.check(&handle, &missing).is_none());
        let delayed = TelemetrySnapshot {
            cpu_interval_ticks: Some(2),
            ..heavy.clone()
        };
        assert!(watchdog.check(&handle, &delayed).is_none());
        assert!(handle.take_attempt_warnings().contention.is_none());
        assert_eq!(watchdog.consecutive_heavily_contended, 0);
        assert_eq!(watchdog.consecutive_contended, 0);
        for _ in 1..EXTERNAL_LOAD_WARN_SAMPLES {
            assert!(watchdog.check(&handle, &heavy).is_none());
        }
        assert!(matches!(
            watchdog.check(&handle, &heavy),
            Some(WatchdogVerdict::Degrade(_))
        ));
    }

    #[test]
    fn a_change_during_a_counter_read_can_affect_both_neighbouring_deltas() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let heavy = external(EXTERNAL_LOAD_ABORT_PCT);
        let start = handle.telemetry_scope();
        handle.begin_module(ModuleId::new("database.oltp").unwrap(), true);
        assert!(handle.finish_module().is_empty());
        assert!(watchdog.observe(&handle, heavy.clone(), Some(start), None));
        assert_eq!(watchdog.consecutive_contended, 0);
        assert!(watchdog.check(&handle, &heavy).is_none());
        assert_eq!(watchdog.consecutive_contended, 0);
        assert!(watchdog.check(&handle, &heavy).is_none());
        assert_eq!(watchdog.consecutive_contended, 1);

        // The transition never masks immediate sensor limits.
        handle.set_load_ceiling_suspended(true);
        let critical = TelemetrySnapshot {
            cpu_critical_margin_c: Some(0.0),
            ..heavy
        };
        assert!(!watchdog.observe(&handle, critical, Some(handle.telemetry_scope()), None));
        assert!(handle.is_cancelled());
    }

    #[test]
    fn a_slow_telemetry_read_never_marks_an_attempt_that_started_later() {
        for next in ["memory.bandwidth", "cpu.mixed"] {
            for abort in [false, true] {
                let handle = watchdog_handle();
                let mut watchdog = Watchdog::for_scope(Scope::VirtualMachine);
                handle.begin_module(ModuleId::new("cpu.mixed").unwrap(), false);
                let count = if abort {
                    EXTERNAL_LOAD_ABORT_SAMPLES
                } else {
                    EXTERNAL_LOAD_WARN_SAMPLES
                };
                for _ in 1..count {
                    watchdog.check(&handle, &external(EXTERNAL_LOAD_ABORT_PCT));
                }
                let start = handle.telemetry_scope();
                handle.finish_module();
                handle.begin_module(ModuleId::new(next).unwrap(), false);
                let proceed = watchdog.observe(
                    &handle,
                    external(EXTERNAL_LOAD_ABORT_PCT),
                    Some(start),
                    None,
                );
                assert_eq!(proceed, !abort);
                assert_eq!(handle.is_cancelled(), abort);
                assert!(handle.take_attempt_warnings().contention.is_none());
                let events = handle.events_since(None).unwrap();
                assert_eq!(events.len(), 1);
                assert!(
                    matches!(&events[0].event, Event::ModuleTelemetry(t) if t.module.is_none())
                );
                if !abort {
                    // This reading belongs to the new attempt. The global
                    // counter has already crossed its warning threshold.
                    assert!(watchdog.observe(
                        &handle,
                        external(EXTERNAL_LOAD_WARN_PCT),
                        Some(handle.telemetry_scope()),
                        None
                    ));
                    assert!(handle
                        .finish_module()
                        .iter()
                        .any(|w| w.code == WarningCode::ExternalLoad));
                }
            }
        }
    }

    #[test]
    fn the_load_abort_is_retained_if_a_new_attempt_crosses_the_threshold() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let poll = |watchdog: &mut Watchdog| {
            watchdog.observe(
                &handle,
                external(EXTERNAL_LOAD_ABORT_PCT),
                Some(handle.telemetry_scope()),
                None,
            )
        };
        handle.begin_module(ModuleId::new("cpu.mixed").unwrap(), false);
        for _ in 1..EXTERNAL_LOAD_ABORT_SAMPLES {
            assert!(poll(&mut watchdog));
        }
        let first = handle.finish_module();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].code, WarningCode::ExternalLoad);
        let second = ModuleId::new("memory.bandwidth").unwrap();
        handle.begin_module(second.clone(), false);
        assert!(!poll(&mut watchdog));
        assert!(handle.is_cancelled());
        let stopped = handle.finish_module();
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].code, WarningCode::ExternalLoad);
        assert!(stopped[0].message.contains("stopped"));
        assert!(matches!(
            &handle.events_since(None).unwrap().last().unwrap().event,
            Event::ModuleWarning(w) if w.module == second && w.warning == stopped[0]
        ));
    }

    #[test]
    fn a_run_wide_threshold_crossing_marks_only_the_module_in_flight() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let poll = |watchdog: &mut Watchdog| {
            assert!(watchdog.observe(
                &handle,
                external(EXTERNAL_LOAD_WARN_PCT),
                Some(handle.telemetry_scope()),
                None
            ));
        };
        handle.begin_module(ModuleId::new("cpu.mixed").unwrap(), false);
        for _ in 1..EXTERNAL_LOAD_WARN_SAMPLES {
            poll(&mut watchdog);
        }
        assert!(handle.finish_module().is_empty());
        handle.begin_module(ModuleId::new("memory.bandwidth").unwrap(), false);
        poll(&mut watchdog);
        assert_eq!(handle.finish_module()[0].code, WarningCode::ExternalLoad);
        poll(&mut watchdog);
        handle.begin_module(ModuleId::new("storage.mixed").unwrap(), false);
        assert!(handle.finish_module().is_empty());
        let events = handle.events_since(None).unwrap();
        let warnings: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::ModuleWarning(warning) => Some(warning.module.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(warnings, ["memory.bandwidth"]);
        assert!(matches!(&events.last().unwrap().event,
            Event::ModuleTelemetry(tick) if tick.module.is_none()));
    }

    #[test]
    fn the_load_warning_distinguishes_the_threshold_from_the_latest_observation() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        for _ in 1..EXTERNAL_LOAD_WARN_SAMPLES {
            watchdog.check(&handle, &external(EXTERNAL_LOAD_WARN_PCT));
        }
        let Some(WatchdogVerdict::Degrade(warning)) = watchdog.check(&handle, &external(60.0))
        else {
            panic!("expected a warning");
        };
        assert!(warning
            .message
            .contains("20 consecutive valid observations"));
        assert!(warning.message.contains("at least 10%"));
        assert!(warning.message.contains("latest estimate was 60%"));
        assert!(!warning.message.contains("seconds"));
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        for _ in 1..EXTERNAL_LOAD_ABORT_SAMPLES {
            watchdog.check(&handle, &external(EXTERNAL_LOAD_ABORT_PCT));
        }
        let Some(WatchdogVerdict::Abort(stop)) = watchdog.check(&handle, &external(90.0)) else {
            panic!("expected the ceiling to stop the run");
        };
        assert!(stop.message.contains("300 consecutive valid observations"));
        assert!(stop.message.contains("at least 40%"));
        assert!(stop.message.contains("latest estimate was 90%"));
        assert!(!stop.message.contains("minutes"));
    }

    /// A container's CPU is not this process's, so the ceiling has no evidence
    /// while a container-based module runs.
    #[test]
    fn the_load_ceiling_is_suspended_for_a_workload_it_cannot_attribute() {
        // The first `darcbench run` over the database modules reported
        // `database.oltp` degraded on an idle host, saying that "work other
        // than this benchmark used 100% of the machine's CPU" - the work being
        // pgbench, inside the container the module had just started. The
        // subtraction in `cpu_external_busy_pct` can only remove this
        // process's own consumption, and a container is not this process's
        // child at any remove.
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::BareMetal);
        let heavy = external(100.0);

        handle.set_load_ceiling_suspended(true);
        for _ in 0..(EXTERNAL_LOAD_ABORT_SAMPLES * 2) {
            assert!(
                watchdog.check(&handle, &heavy).is_none(),
                "the ceiling fired on the benchmark's own container"
            );
        }
        assert!(handle.take_attempt_warnings().contention.is_none());

        // And the disclosure survives the suspension being lifted, because the
        // bundle is written after every module has finished.
        handle.set_load_ceiling_suspended(false);
        assert!(
            handle
                .guards_not_enforced()
                .iter()
                .any(|g| g.contains("suspended")),
            "a ceiling that was not enforced must say so: {:?}",
            handle.guards_not_enforced()
        );

        // The first delta can include the container's final interval.
        assert!(watchdog.check(&handle, &heavy).is_none());
        assert_eq!(watchdog.consecutive_contended, 0);
        // Every subsequent eligible delta counts from a clean tally.
        for _ in 0..(EXTERNAL_LOAD_WARN_SAMPLES - 1) {
            assert!(watchdog.check(&handle, &heavy).is_none());
        }
        assert!(watchdog.check(&handle, &heavy).is_some());
    }

    /// A guard that was never armed and a guard that never fired produce the
    /// same bundle unless the absence is written down. It is the difference
    /// between "nothing competed with this run" and "nobody was watching".
    #[test]
    fn a_guard_that_could_not_be_armed_says_so_in_the_bundle() {
        let absent = Watchdog::for_scope(Scope::Container).disclosures();
        // A cgroup quota below the host's CPU count is the same situation
        // reached by evidence rather than by a label, and it is the case scope
        // detection misses: `/sys` is mounted inside a container, so DMI reads
        // fine and the scope comes back `BareMetal`.
        let host =
            |quota, affinity| LoadGuard::classify(Scope::BareMetal, quota, Some(64), affinity, 2);
        let quota_bound = Watchdog::new(host(CpuQuota::Limited(2.0), Some(64)));
        assert_eq!(quota_bound.disclosures().len(), 1);
        assert_eq!(host(CpuQuota::Limited(64.0), Some(64)), LoadGuard::Active);
        assert_eq!(
            host(CpuQuota::NoVisibleLimit, Some(2)),
            LoadGuard::Unavailable
        );
        assert_eq!(host(CpuQuota::Unresolved, Some(64)), LoadGuard::Uncertain);
        let mut uncertain = Watchdog::new(LoadGuard::Uncertain);
        assert!(uncertain.disclosures().is_empty());
        let handle = watchdog_handle();
        for _ in 1..EXTERNAL_LOAD_ABORT_SAMPLES {
            uncertain.check(&handle, &external(EXTERNAL_LOAD_ABORT_PCT));
        }
        assert!(matches!(
            uncertain.check(&handle, &external(EXTERNAL_LOAD_ABORT_PCT)),
            Some(WatchdogVerdict::Abort(_))
        ));
        assert_eq!(absent.len(), 1, "{absent:?}");
        assert!(
            absent[0].contains("load ceiling") && absent[0].to_lowercase().contains("container"),
            "the disclosure must name the guard and the reason: {}",
            absent[0]
        );

        for scope in [Scope::BareMetal, Scope::VirtualMachine, Scope::Unknown] {
            assert!(
                Watchdog::for_scope(scope).disclosures().is_empty(),
                "{scope:?} enforces the ceiling and must claim nothing about it"
            );
        }
    }

    #[test]
    fn a_lost_interpreter_counter_holds_the_load_guard_through_recovery() {
        let handle = watchdog_handle();
        let mut watchdog = Watchdog::for_scope(Scope::VirtualMachine);
        let heavy = external(EXTERNAL_LOAD_ABORT_PCT);
        for _ in 1..EXTERNAL_LOAD_ABORT_SAMPLES {
            watchdog.check(&handle, &heavy);
        }
        let missing = TelemetrySnapshot {
            cpu_busy_pct: 80.0,
            cpu_external_unavailable: true,
            ..Default::default()
        };
        for _ in 0..2 {
            assert!(watchdog.check(&handle, &missing).is_none());
        }
        assert!(matches!(
            watchdog.check(&handle, &heavy),
            Some(WatchdogVerdict::Abort(_))
        ));
        let mut watchdog = Watchdog::for_scope(Scope::VirtualMachine);
        for _ in 1..EXTERNAL_LOAD_WARN_SAMPLES {
            watchdog.check(&handle, &heavy);
        }
        assert!(watchdog.check(&handle, &missing).is_none());
        assert!(matches!(
            watchdog.check(&handle, &heavy),
            Some(WatchdogVerdict::Degrade(_))
        ));
        let critical = TelemetrySnapshot {
            cpu_temp_c: Some(95.0),
            cpu_critical_margin_c: Some(0.0),
            ..missing
        };
        assert!(matches!(
            watchdog.check(&handle, &critical),
            Some(WatchdogVerdict::Abort(_))
        ));
    }

    #[test]
    fn only_approved_interpreters_register_with_the_run_cpu_observer() {
        for id in ["php.runtime", "node.runtime", "database.cache", "cpu.mixed"] {
            let reporter = RunReporter {
                handle: watchdog_handle(),
                module: ModuleId::new(id).unwrap(),
            };
            let mut sampler = TelemetrySampler::new();
            reporter.interpreter_event(InterpreterEvent::Started(std::process::id()));
            // The agent itself cannot be its own interpreter child.
            sampler.sample_with_interpreter(&reporter.handle.interpreter);
            reporter.interpreter_event(InterpreterEvent::Reaping);
            reporter.interpreter_event(InterpreterEvent::Finished);
            assert_eq!(
                reporter.handle.interpreter.incomplete(),
                id.ends_with(".runtime")
            );
            let guards = reporter.handle.guards_not_enforced();
            assert_eq!(guards.len(), usize::from(id.ends_with(".runtime")));
            assert!(guards.iter().all(|g| g.starts_with("Live interpreter CPU")));
            assert!(reporter.handle.finish_module().is_empty());
        }
    }

    fn watchdog_handle() -> Arc<RunHandle> {
        RunHandle::new(
            RunId::try_new().expect("id"),
            Profile::Endurance,
            vec![],
            Some(Duration::from_secs(3600)),
        )
    }

    #[test]
    fn telemetry_allowance_covers_a_sensor_rich_tick_and_its_cpu_counters() {
        use darcbench_protocol::events::{CgroupCpuInterval, CpuTimeInterval};
        let handle = watchdog_handle();
        let tick = TelemetrySnapshot {
            cpu_busy_pct: 56.56565656565656,
            cpu_external_busy_pct: 2.566736544056987,
            cpu_iowait_pct: 1.5151515151515151,
            cpu_steal_pct: 0.5050505050505051,
            cpu_interval_ticks: Some(1),
            cpu_time: Some(CpuTimeInterval {
                busy_ticks: 112,
                iowait_ticks: 3,
                steal_ticks: 1,
                total_ticks: 198,
                elapsed_ns: 1_000_020_000,
                process_ticks: 108,
                online_cpus: 2,
                ticks_per_second: 100,
            }),
            cgroup_cpu: Some(CgroupCpuInterval {
                elapsed_usec: 1_000_030,
                usage_usec: 1_087_932,
                periods: Some(10),
                throttled_periods: Some(5),
                throttled_usec: Some(225_468),
            }),
            procfs: Some(darcbench_protocol::events::ProcfsReadings {
                load1: true,
                memory: true,
                swap: true,
            }),
            load1: 2.25,
            agent_rss_bytes: Some(8 << 30),
            mem_used_bytes: 18 << 30,
            mem_total_bytes: 32 << 30,
            swap_used_bytes: 123 << 20,
            cpu_temp_c: Some(74.5),
            cpu_freq_mhz: Some(2552.354),
            cpu_critical_margin_c: Some(11.5),
            cpu_critical_margin_partial: true,
            psi_cpu_some_avg10: Some(32.55),
            psi_io_some_avg10: Some(4.36),
            psi_mem_some_avg10: Some(0.79),
            disk_read_bytes_per_s: 789_421_736,
            disk_write_bytes_per_s: 354_889_341,
            net_rx_bytes_per_s: 1_105_232_567,
            net_tx_bytes_per_s: 15_286_976,
            ..Default::default()
        };
        handle.record_telemetry(Some(ModuleId::new("storage.mixed").unwrap()), tick);
        let bytes = handle.record.lock().unwrap().ndjson.len();
        let plan = crate::evidence_cost::EvidencePlan::default();
        let allowance = plan.cost(1, 1).output - plan.cost(1, 0).output;
        assert!(
            bytes <= allowance,
            "{bytes} bytes exceed {allowance} reserved"
        );
        assert!(2 * std::mem::size_of::<TelemetrySnapshot>() <= 1024);
    }

    fn external(pct: f64) -> TelemetrySnapshot {
        TelemetrySnapshot {
            cpu_busy_pct: 100.0,
            cpu_external_busy_pct: pct,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn event_stream_is_gapless_and_terminates() {
        let manager = manager();
        let handle = manager
            .run_to_completion(Profile::Quick, one_module(), None)
            .await
            .expect("run");

        let events = handle.events_since(None).expect("events");
        assert!(events.len() > 20, "only {} events", events.len());
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.seq, index as u64, "sequence numbers must be gapless");
            assert_eq!(event.protocol, PROTOCOL_VERSION);
            assert_eq!(event.run_id, handle.id);
        }
        assert!(events.first().is_some_and(|e| e.kind() == "run.created"));
        assert!(events.last().is_some_and(|e| e.event.is_stream_terminal()));

        // The ordered lifecycle a client depends on.
        let kinds: Vec<&str> = events.iter().map(|e| e.kind()).collect();
        for expected in [
            "run.created",
            "run.preflight.started",
            "run.preflight.completed",
            "module.started",
            "module.sample",
            "module.completed",
            "score.provisional",
            "score.final",
            "run.completed",
        ] {
            assert!(
                kinds.contains(&expected),
                "missing `{expected}` in {kinds:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    /// Exercise both interruption paths with an in-memory worker. Holding
    /// the operation lock also prevents a real start if admission regresses.
    async fn interrupted_run(
        signal: impl std::future::Future<Output = ()>,
        observer: impl std::future::Future<Output = Result<(), &'static str>>,
    ) -> Option<Result<(), &'static str>> {
        use std::future::Future;
        use std::task::{Context, Waker};

        let manager = manager();
        let lease = crate::artifacts::operation_lock(&manager.state_dir).unwrap();
        let handle = watchdog_handle();
        handle.set_state(RunState::Running);
        manager.runs.write().unwrap().handles.push(handle.clone());

        let mut shutdown = std::pin::pin!(crate::supervise(&manager, signal, observer));
        let mut context = Context::from_waker(Waker::noop());
        assert!(shutdown.as_mut().poll(&mut context).is_pending());
        assert!(handle.is_cancelled());
        assert!(matches!(
            manager.start(quick_plan(&manager), true),
            Err(RunError::ShuttingDown)
        ));
        handle.set_state(RunState::Finalizing);
        assert!(shutdown.as_mut().poll(&mut context).is_pending());
        handle.set_state(RunState::Cancelled);
        let result = shutdown.await;
        assert!(matches!(
            manager.start(quick_plan(&manager), false),
            Err(RunError::ShuttingDown)
        ));
        assert_eq!(manager.list().len(), 1);
        drop(lease);
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
        result
    }

    #[tokio::test]
    async fn shutdown_signal_stops_admission_and_waits_for_finalization() {
        let result = interrupted_run(std::future::ready(()), std::future::pending()).await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn observer_failure_is_returned_after_the_worker_stops() {
        let error = Err("terminal unavailable");
        let result = interrupted_run(std::future::pending(), std::future::ready(error)).await;
        assert_eq!(result, Some(error));
    }

    #[tokio::test]
    async fn idle_shutdown_keeps_finished_runs_and_refuses_new_ones() {
        let manager = manager();
        let lease = crate::artifacts::operation_lock(&manager.state_dir).unwrap();
        let handle = watchdog_handle();
        handle.set_state(RunState::Completed);
        manager.runs.write().unwrap().handles.push(handle.clone());
        assert_eq!(
            crate::supervise(&manager, std::future::pending(), std::future::ready(())).await,
            Some(())
        );
        manager.shutdown().await;
        assert!(!handle.is_cancelled());
        assert!(matches!(
            manager.start(quick_plan(&manager), false),
            Err(RunError::ShuttingDown)
        ));
        drop(lease);
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_one_run_may_be_active_at_a_time() {
        let manager = manager();
        let first = manager
            .start(quick_plan(&manager), false)
            .expect("first run");
        let second = manager.start(quick_plan(&manager), false);
        assert!(matches!(second, Err(RunError::AlreadyRunning(_))));

        first.cancel();
        while !first.state().is_terminal() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // Once the first is terminal, a new run is allowed again.
        let third = manager.start(quick_plan(&manager), false);
        assert!(third.is_ok());
        if let Ok(handle) = third {
            handle.cancel();
            while !handle.state().is_terminal() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancellation_produces_a_terminal_invalid_bundle() {
        let manager = manager();
        let handle = manager.start(quick_plan(&manager), false).expect("run");

        // Wait for the run to actually reach `Running` rather than sleeping a
        // fixed interval and hoping. The fixed 400 ms this replaces was enough
        // on an idle machine and not enough under the full suite, where dozens
        // of tests compete for the same cores: preflight had not finished, the
        // cancel landed on a run that was still in `Preflight`, and the test
        // failed for a reason that had nothing to do with what it tests.
        //
        // Cancelling from `Preflight` is a legitimate thing to do and reaches a
        // different path; this test is about cancelling work in progress, so it
        // says so instead of timing it.
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let started = || {
            handle
                .events
                .read()
                .unwrap()
                .as_ref()
                .unwrap()
                .replay
                .iter()
                .any(|e| matches!(e.event, Event::ModuleStarted(_)))
        };
        while !started() && !handle.state().is_terminal() && Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(started(), "cancellation requires a module in progress");
        assert_eq!(
            handle.state(),
            RunState::Running,
            "run never reached Running, so this would not be testing cancellation of work"
        );
        handle.note_contention(&Warning {
            code: WarningCode::ExternalLoad,
            message: "Controlled contention during a cancelled attempt".into(),
            metric_key: None,
        });
        handle.cancel();

        // A liveness bound, not a performance assertion: it exists so a run
        // that never terminates fails the test instead of hanging it, and it
        // costs nothing when the run terminates promptly. Generous because
        // finalising - signing, rendering, writing - competes with the rest of
        // the suite for the same cores, and this failed at 30 s having reached
        // `Finalizing`, which is the run working correctly and slowly.
        let deadline = Instant::now() + std::time::Duration::from_secs(120);
        while !handle.state().is_terminal() && Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        assert_eq!(
            handle.state(),
            RunState::Cancelled,
            "a cancelled run must reach a terminal state"
        );
        let bundle = handle
            .bundle()
            .expect("a cancelled run still produces a bundle");
        assert_eq!(bundle.verdict.state, ResultState::Invalid);
        bundle.verify_signature().expect("signed cancellation");
        let attempt = bundle.modules.last().expect("cancelled attempt");
        assert_eq!(attempt.status, ModuleStatus::Cancelled);
        assert_eq!(attempt.cycle, 0);
        assert_eq!(handle.summary().progress, 0.0);
        assert!(attempt.metrics.is_empty());
        assert!(attempt.error.is_none());
        assert!(attempt
            .warnings
            .iter()
            .any(|w| w.code == WarningCode::ExternalLoad));
        assert!(darcbench_report::verify_offline(bundle).evidence.is_ok());
        assert!(bundle
            .verdict
            .reasons
            .contains(&darcbench_protocol::VerdictReason::Interrupted));
        // Cancellation must not corrupt the event stream.
        let events = handle.events_since(None).expect("events");
        assert!(events.last().is_some_and(|e| e.event.is_stream_terminal()));

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    /// A run that reports itself terminal must already have its artifacts on
    /// disk.
    ///
    /// Regression: the terminal state was published before `events.ndjson` was
    /// written, so anything that waits for completion and then reads the run
    /// directory - `darcbench run`, and the Phase 5 uploader - could observe a
    /// finished run with a missing event log.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn artifacts_are_written_under_the_run_directory() {
        let manager = manager();
        let handle = manager
            .run_to_completion(Profile::Quick, one_module(), None)
            .await
            .expect("run");

        let dir = manager.state_dir.join("runs").join(handle.id.as_str());
        for name in ["bundle.json", "report.html", "events.ndjson"] {
            let path = dir.join(name);
            assert!(path.exists(), "{} was not written", path.display());
            assert!(std::fs::metadata(&path)
                .map(|m| m.len() > 0)
                .unwrap_or(false));
        }

        // The persisted bundle must verify after being read back from disk.
        let raw = std::fs::read_to_string(dir.join("bundle.json")).expect("read");
        let reloaded: Bundle = serde_json::from_str(&raw).expect("parse");
        reloaded
            .verify_signature()
            .expect("persisted bundle must verify");

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    /// A completed run must be listable without opening its bundle, and the
    /// index must agree with what is on disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_completed_run_is_indexed_and_survives_a_new_manager() {
        let manager = manager();
        let handle = manager
            .run_to_completion(Profile::Quick, one_module(), None)
            .await
            .expect("run");

        let indexed = manager
            .index()
            .get(handle.id.as_str())
            .expect("index query")
            .expect("the run that just finished must be in the index");
        assert_eq!(indexed.profile, Profile::Custom.as_str());
        assert_eq!(
            indexed.bundle_digest,
            handle.bundle().and_then(|b| b.digest().ok()).unwrap(),
            "the index must name the bundle it indexed"
        );

        // The point of `reconcile`: a second process, with its own index,
        // rebuilds the same history from the bundles alone. This is also the
        // regression the merged run list depends on - a fresh `serve` used to
        // report zero runs next to a directory full of them.
        let second = Arc::new(RunManager::new(
            manager.state_dir.clone(),
            manager.key.clone(),
        ));
        assert!(
            second.list().is_empty(),
            "a new manager has executed no runs of its own"
        );
        second.reconcile_index();
        let rebuilt = second
            .index()
            .list(10)
            .expect("list")
            .into_iter()
            .map(|run| run.run_id)
            .collect::<Vec<_>>();
        assert_eq!(rebuilt, vec![handle.id.to_string()]);

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn persisted_event_log_contains_the_terminal_event() {
        // Regression: the event log used to be written inside `persist`, which
        // runs before `run.completed` is emitted, so the file on disk was
        // missing the terminal event and a consumer replaying from it could
        // never tell the run had finished.
        let manager = manager();
        let handle = manager
            .run_to_completion(Profile::Quick, one_module(), None)
            .await
            .expect("run");
        let path = manager
            .state_dir
            .join("runs")
            .join(handle.id.as_str())
            .join("events.ndjson");

        let raw = std::fs::read_to_string(&path).expect("event log");
        let events: Vec<darcbench_protocol::Envelope> = raw
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid envelope"))
            .collect();

        assert!(!events.is_empty());
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.seq, index as u64, "persisted log must be gapless");
        }
        let last = events.last().expect("last");
        assert!(
            last.event.is_stream_terminal(),
            "persisted log must end with a terminal event, ended with `{}`",
            last.kind()
        );

        // `final_seq` must account for every event, including itself.
        let in_memory = handle.events_since(None).expect("events");
        assert_eq!(
            events.len(),
            in_memory.len(),
            "disk log must match the in-memory stream"
        );

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn replay_returns_only_newer_events() {
        let manager = manager();
        let handle = manager
            .run_to_completion(Profile::Quick, one_module(), None)
            .await
            .expect("run");
        let all = handle.events_since(None).expect("all");
        let after_five = handle.events_since(Some(5)).expect("subset");
        assert_eq!(after_five.len(), all.len() - 6);
        assert!(after_five.iter().all(|e| e.seq > 5));

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    /// The single-run guard must hold under concurrent starts.
    ///
    /// Regression: the check used a read lock that was released before the
    /// write lock that inserted the handle, so two simultaneous requests could
    /// both see an idle agent and both spawn a CPU-saturating benchmark.
    /// The registry must shed finished runs, and must not shed the two kinds
    /// that would become unanswerable if it did.
    #[test]
    fn eviction_keeps_what_disk_cannot_answer_for() {
        let manager = manager();
        crate::config::ensure_private_directory(&manager.state_dir.join("runs")).unwrap();

        let push = |state: RunState, with_bundle: bool| {
            let handle =
                RunHandle::new(RunId::try_new().expect("id"), Profile::Quick, vec![], None);
            handle.set_state(state);
            if with_bundle {
                let dir = manager.run_dir(&handle.id);
                crate::config::create_private_directory(&dir).expect("run dir");
                crate::artifacts::write_new(&dir.join("bundle.json"), b"{}").expect("bundle");
                handle
                    .published
                    .set(std::fs::metadata(dir.join("bundle.json")).unwrap())
                    .unwrap();
            }
            manager
                .runs
                .write()
                .expect("registry")
                .handles
                .push(handle.clone());
            handle.id.clone()
        };

        // Old, finished, and readable from disk: the only kind that may go.
        let mut evictable = Vec::new();
        for _ in 0..(RETAINED_RUNS_IN_MEMORY * 2) {
            evictable.push(push(RunState::Completed, true));
        }
        // Finished but wrote no bundle - a failure whose detail lives only here.
        let bundleless = push(RunState::Failed, false);
        // Still running: memory is authoritative for it.
        let live = push(RunState::Running, false);

        {
            let mut runs = manager.runs.write().expect("registry");
            manager.evict_replayable(&mut runs.handles);
        }

        assert!(
            manager.get(&live).is_some(),
            "a run in flight must never be evicted"
        );
        assert!(
            manager.get(&bundleless).is_some(),
            "a finished run with no bundle on disk has nothing to fall back to"
        );

        let retained = evictable
            .iter()
            .filter(|id| manager.get(id).is_some())
            .count();
        assert_eq!(
            retained, RETAINED_RUNS_IN_MEMORY,
            "the newest {RETAINED_RUNS_IN_MEMORY} replayable runs stay resident"
        );
        // Newest kept, oldest dropped - not an arbitrary subset.
        assert!(
            manager.get(evictable.last().expect("last")).is_some(),
            "the most recent finished run must stay resident"
        );
        assert!(
            manager.get(evictable.first().expect("first")).is_none(),
            "the oldest finished run must be the one to go"
        );

        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_starts_cannot_both_win_the_single_run_slot() {
        let manager = manager();
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let manager = manager.clone();
            tasks.push(tokio::task::spawn_blocking(move || {
                manager.start(quick_plan(&manager), false).is_ok()
            }));
        }

        let mut accepted = 0;
        for task in tasks {
            if task.await.unwrap_or(false) {
                accepted += 1;
            }
        }
        assert_eq!(
            accepted, 1,
            "exactly one concurrent start may be accepted, got {accepted}"
        );
        assert_eq!(
            manager.list().len(),
            1,
            "a rejected start must not leave a run behind"
        );

        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&manager.state_dir);
    }

    #[test]
    fn admission_discards_stale_runs_even_below_the_replay_limit() {
        let manager = manager();
        let deleted = manager.publish_test_run(60);
        let kept = manager.publish_test_run(0);
        std::fs::remove_dir_all(manager.run_dir(&deleted)).unwrap();
        {
            let mut runs = manager.runs.write().unwrap();
            manager.evict_replayable(&mut runs.handles);
            assert_eq!(runs.handles.len(), 1);
            assert_eq!(runs.handles[0].id, kept);
        }
        // A regular file replacement must not revive the cached bundle.
        let bundle = manager.run_dir(&kept).join("bundle.json");
        std::fs::remove_file(&bundle).unwrap();
        crate::artifacts::write_new(&bundle, b"{}").unwrap();
        assert!(manager.get(&kept).is_none());
        assert!(manager.stored_bundle(&kept).is_none());
        std::fs::remove_dir_all(&manager.state_dir).unwrap();
    }

    #[test]
    fn unknown_modules_are_rejected_before_a_run_is_created() {
        let manager = manager();
        let bogus = vec![ModuleId::new("nope.nope").expect("id")];
        let result = RunPlan::resolve(manager.registry(), Profile::Custom, Some(bogus), None);
        assert!(matches!(result, Err(RunError::UnknownModules(_))));
        assert!(
            manager.list().is_empty(),
            "a rejected request must not create a run"
        );
    }

    #[test]
    fn log_only_is_gapless_beyond_the_live_replay_limit() {
        use sha2::Digest;
        let handle = RunHandle::with_delivery(
            RunId::try_new().unwrap(),
            Profile::Quick,
            vec![],
            None,
            EventDelivery::LogOnly,
        );
        assert!(handle.events.read().unwrap().is_none());
        assert!(matches!(
            handle.subscribe().try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ));
        let n = REPLAY_BUFFER + 17;
        for i in 0..n {
            handle.emit(Event::Heartbeat(Heartbeat {
                state: RunState::Running,
                last_seq: i.saturating_sub(1) as u64,
            }));
        }
        assert!(handle.events_since(None).is_none());
        assert!(handle.events_since(Some(0)).is_none());
        assert_eq!(handle.last_seq() + 1, n as u64);
        let mut record = handle.record.lock().unwrap();
        assert!(!record.failed);
        record.ndjson.seal();
        assert!((record.ndjson.retained_bytes() as u64) < record.ndjson.len());
        let mut digest = sha2::Sha256::new();
        let restored = record.ndjson.restored();
        let mut lines = restored.split(|&b| b == b'\n');
        for i in 0..n {
            let e: Envelope = serde_json::from_slice(lines.next().unwrap()).unwrap();
            assert_eq!(e.seq, i as u64);
            digest.update(darcbench_report::canonical_json(&e).unwrap());
            digest.update(b"\n");
        }
        assert_eq!(lines.next(), Some(&[][..]));
        assert_eq!(lines.next(), None);
        assert_eq!(
            record.digest_so_far(),
            format!("sha256:{}", hex::encode(digest.finalize()))
        );
    }

    #[test]
    fn an_unobserved_terminal_event_moves_into_replay_and_closes_the_stream() {
        use sha2::Digest;

        let handle = watchdog_handle();
        let validator_version = "fixture".to_string();
        let allocation = validator_version.as_ptr();
        handle.emit(Event::RunCompleted(RunCompleted {
            state: RunState::Cancelled,
            verdict: darcbench_protocol::Verdict {
                state: ResultState::Invalid,
                reasons: vec![],
                validator_version,
            },
            duration_ms: 1,
            modules_completed: 0,
            modules_failed: 0,
            final_seq: 0,
        }));

        let events = handle.events.read().unwrap();
        let envelope = events.as_ref().unwrap().replay.back().unwrap();
        assert!(matches!(
            &envelope.event,
            Event::RunCompleted(done) if done.verdict.validator_version.as_ptr() == allocation
        ));
        assert!(matches!(
            handle.subscribe().try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ));

        let record = handle.record.lock().unwrap();
        let mut wire = serde_json::to_vec(envelope).unwrap();
        wire.push(b'\n');
        assert_eq!(record.ndjson.restored(), wire);
        let mut canonical = darcbench_report::canonical_json(envelope).unwrap();
        canonical.push(b'\n');
        assert_eq!(
            record.digest_so_far(),
            format!("sha256:{}", hex::encode(sha2::Sha256::digest(canonical)))
        );
    }

    #[test]
    fn an_encoding_error_discards_only_the_partial_line_and_blocks_publication() {
        let mut record = EventRecord::new();
        record.append_line(&1).unwrap();
        // A tuple key fails after the opening brace has reached the writer.
        let invalid = std::collections::BTreeMap::from([((1, 2), 3)]);
        assert!(record.append_line(&invalid).is_err());
        record.append_line(&4).unwrap();
        assert_eq!(record.ndjson.restored(), b"1\n4\n");
        assert!(record.failed);
    }

    /// Subscribing before snapshotting the backlog must leave no gap.
    ///
    /// Regression: the SSE handler took the backlog first and subscribed
    /// second, so an event emitted in between reached neither. Near the end of
    /// a run the lost event is typically `run.completed`, and the dashboard
    /// would sit at "running" forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn subscribe_then_backlog_covers_every_event() {
        let handle = RunHandle::new(RunId::try_new().expect("id"), Profile::Quick, vec![], None);

        for _ in 0..5 {
            handle.emit(Event::Heartbeat(Heartbeat {
                state: RunState::Running,
                last_seq: 0,
            }));
        }

        // --- the broken order, to prove the ordering is what matters -------
        // Snapshot first, subscribe second: an event emitted in the window
        // between them lands in neither, and is lost with no way to detect it.
        let stale_backlog = handle.events_since(None).expect("backlog");
        handle.emit(Event::Heartbeat(Heartbeat {
            state: RunState::Running,
            last_seq: 5,
        }));
        let mut late_subscriber = handle.subscribe();

        let mut lost = collect(&stale_backlog, &mut late_subscriber);
        lost.sort_unstable();
        assert_eq!(
            lost,
            (0..5).collect::<Vec<u64>>(),
            "precondition: the backlog-then-subscribe order really does drop seq 5"
        );

        // --- the order the handler actually uses ---------------------------
        let mut live = handle.subscribe();
        let backlog = handle.events_since(None).expect("backlog");

        handle.emit(Event::RunCompleted(RunCompleted {
            state: RunState::Completed,
            verdict: darcbench_protocol::Verdict {
                state: ResultState::Local,
                reasons: vec![],
                validator_version: "test".into(),
            },
            duration_ms: 1,
            modules_completed: 0,
            modules_failed: 0,
            final_seq: 7,
        }));

        let mut seen = collect(&backlog, &mut live);
        assert!(matches!(
            live.try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ));
        let mut resumed = handle.subscribe();
        assert_eq!(handle.events_since(Some(handle.last_seq())), Some(vec![]));
        assert!(matches!(
            resumed.try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ));
        seen.sort_unstable();
        assert_eq!(
            seen,
            (0..7).collect::<Vec<u64>>(),
            "backlog plus live stream must cover every sequence number exactly once"
        );
    }

    /// Mirrors the SSE handler's merge: replay the backlog, then take live
    /// events strictly newer than the last replayed one.
    fn collect(
        backlog: &[darcbench_protocol::Envelope],
        live: &mut tokio::sync::broadcast::Receiver<darcbench_protocol::Envelope>,
    ) -> Vec<u64> {
        let highest_replayed = backlog.last().map(|e| e.seq);
        let mut seen: Vec<u64> = backlog.iter().map(|e| e.seq).collect();
        while let Ok(envelope) = live.try_recv() {
            if highest_replayed.is_none_or(|seq| envelope.seq > seq) {
                seen.push(envelope.seq);
            }
        }
        seen
    }

    /// The audit log survives a run longer than the replay buffer.
    ///
    /// Regression, and one the endurance profile is the first thing to reach:
    /// `events.ndjson` and `events_digest` were both derived from the bounded
    /// replay buffer. Once a run emits more than `REPLAY_BUFFER` events the
    /// buffer evicts its prefix, so the log written to disk began part-way
    /// through the run - at a nonzero sequence number - while `event_count`
    /// went on reporting the complete total. A quick run never got close;
    /// an hour of 1 Hz telemetry passes it comfortably.
    #[test]
    fn the_event_log_is_complete_even_past_the_replay_window() {
        let handle = RunHandle::new(
            RunId::try_new().expect("id"),
            Profile::Endurance,
            vec![],
            None,
        );

        let overflow = REPLAY_BUFFER + 500;
        for _ in 0..overflow {
            handle.emit(Event::Heartbeat(Heartbeat {
                state: RunState::Running,
                last_seq: 0,
            }));
        }

        // The replay buffer is *supposed* to have dropped its prefix.
        let replayable = handle.events_since(None).expect("events");
        assert_eq!(replayable.len(), REPLAY_BUFFER);
        assert_eq!(replayable[0].seq, (overflow - REPLAY_BUFFER) as u64);

        // The record must not have.
        let record = handle.record.lock().expect("record");
        let restored = record.ndjson.restored();
        let lines: Vec<&[u8]> = restored
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            lines.len(),
            overflow,
            "the permanent record must hold every event, not the last {REPLAY_BUFFER}"
        );

        let envelopes: Vec<Envelope> = lines
            .iter()
            .map(|line| serde_json::from_slice(line).expect("valid envelope"))
            .collect();
        assert_eq!(
            envelopes.first().map(|e| e.seq),
            Some(0),
            "the log must start at the beginning of the run, not part-way through it"
        );
        for (index, envelope) in envelopes.iter().enumerate() {
            assert_eq!(envelope.seq, index as u64, "the record must be gapless");
        }
        assert_eq!(
            handle.last_seq() + 1,
            envelopes.len() as u64,
            "`event_count` must describe the log that was actually written"
        );
    }

    /// Concurrent emitters must never reorder the stream.
    ///
    /// Regression: the sequence number was allocated with a `fetch_add` outside
    /// the replay-buffer lock, so the module thread and the 1 Hz telemetry task
    /// could interleave between allocating `seq` and appending. The buffer,
    /// `events.ndjson` and the live SSE stream could then all carry a lower
    /// sequence number after a higher one - and because every client folds the
    /// stream by `seq` and ignores anything not newer than what it has, the
    /// reordered event is silently dropped rather than merely displayed oddly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_emitters_produce_a_totally_ordered_stream() {
        let handle = RunHandle::new(RunId::try_new().expect("id"), Profile::Quick, vec![], None);

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let handle = handle.clone();
            tasks.push(tokio::task::spawn_blocking(move || {
                for _ in 0..128 {
                    handle.emit(Event::Heartbeat(Heartbeat {
                        state: RunState::Running,
                        last_seq: 0,
                    }));
                }
            }));
        }
        for task in tasks {
            let _ = task.await;
        }

        let events = handle.events_since(None).expect("events");
        assert_eq!(events.len(), 8 * 128);
        for (index, event) in events.iter().enumerate() {
            assert_eq!(
                event.seq, index as u64,
                "the replay buffer must be gapless and strictly ascending"
            );
        }
    }

    /// Eviction keeps the buffer ordered, bounded, and honest about the gap.
    #[test]
    fn the_replay_buffer_evicts_oldest_first_and_refuses_a_lost_position() {
        let handle = RunHandle::new(RunId::try_new().expect("id"), Profile::Quick, vec![], None);
        for _ in 0..(REPLAY_BUFFER + 64) {
            handle.emit(Event::Heartbeat(Heartbeat {
                state: RunState::Running,
                last_seq: 0,
            }));
        }

        let events = handle.events_since(None).expect("events");
        assert_eq!(events.len(), REPLAY_BUFFER, "the buffer must stay bounded");
        assert_eq!(
            events.first().map(|e| e.seq),
            Some(64),
            "the oldest events, not the newest, must be the ones dropped"
        );
        assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));

        // A client resuming from a position that has fallen out must be told to
        // refetch rather than handed a gap it cannot detect.
        assert!(
            handle.events_since(Some(10)).is_none(),
            "an evicted resume point must produce `replay_unavailable`"
        );
        // The boundary case: seq 63 is gone, but the client's next needed event
        // (64) is still the oldest one buffered, so the replay is complete.
        assert!(handle.events_since(Some(63)).is_some());

        let tail = handle.events_since(Some(4000)).expect("tail");
        assert!(tail.iter().all(|e| e.seq > 4000));
    }

    /// `Last-Event-ID` is caller-supplied, so the resume arithmetic must not
    /// overflow: `u64::MAX + 1` panics a debug build and wraps in a release one.
    #[test]
    fn a_hostile_last_event_id_cannot_overflow_the_resume_check() {
        let handle = RunHandle::new(RunId::try_new().expect("id"), Profile::Quick, vec![], None);
        for _ in 0..(REPLAY_BUFFER + 1) {
            handle.emit(Event::Heartbeat(Heartbeat {
                state: RunState::Running,
                last_seq: 0,
            }));
        }
        // Nothing after u64::MAX exists, so an empty replay is the honest
        // answer; the point of the test is that it returns at all.
        assert_eq!(
            handle.events_since(Some(u64::MAX)).map(|e| e.len()),
            Some(0)
        );
    }

    /// A run with nothing to run is refused rather than started empty.
    ///
    /// This used to be asserted against `Profile::WebOnly`, which resolved to
    /// no modules while `web.static` did not exist. It does now, so the case is
    /// made with an explicitly empty module list - the only way left to ask for
    /// a run of nothing, and the one an API caller can actually produce.
    #[test]
    fn a_run_with_no_modules_is_rejected() {
        let manager = manager();
        assert!(matches!(
            RunPlan::resolve(manager.registry(), Profile::Custom, Some(vec![]), None),
            Err(RunError::NoModules(Profile::Custom))
        ));
    }

    /// The web profile runs the web modules, in the order the registry declares.
    #[test]
    fn the_web_profile_resolves_to_the_web_modules() {
        let manager = manager();
        let modules = manager
            .registry()
            .modules_for_profile(Profile::WebOnly)
            .into_iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            modules,
            vec![
                "web.static".to_string(),
                "php.runtime".to_string(),
                "node.runtime".to_string()
            ]
        );
        // The runtime modules execute an interpreter the operator installed,
        // and most machines have neither. A standard run must not be downgraded
        // for that; see docs/adr/0013-executing-a-discovered-runtime.md.
        for runtime in ["php.runtime", "node.runtime"] {
            assert!(!manager
                .registry()
                .modules_for_profile(Profile::Standard)
                .iter()
                .any(|id| id.as_str() == runtime));
        }
    }

    /// Only a profile that cycles has a duration to override.
    ///
    /// This is the property the API and CLI guards enforce; pinning it here
    /// means a future profile that starts cycling gets the override for free,
    /// and one that does not cannot be turned into an all-day workload by
    /// attaching a duration to it.
    #[test]
    fn only_endurance_has_a_duration_to_override() {
        for profile in [
            Profile::Quick,
            Profile::Standard,
            Profile::Deep,
            Profile::ReadOnly,
            Profile::WebOnly,
            Profile::Custom,
        ] {
            assert!(
                profile.cycle_target_minutes().is_none(),
                "{profile} does not cycle, so a duration override must be refused for it"
            );
        }
        assert_eq!(
            Profile::Endurance.cycle_target_minutes(),
            Some(darcbench_protocol::ENDURANCE_DEFAULT_MINUTES)
        );
    }
}
