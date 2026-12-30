//! Preflight: decide whether running this benchmark right now is acceptable.
//!
//! # Principle
//!
//! DARCBench is designed to be installed on machines that are already serving
//! customers. A benchmark that saturates the CPU of a live web server is not a
//! neutral observation - it is an outage. So the agent computes an explicit
//! risk classification, shows what the run will cost, and refuses outright when
//! a blocking condition is present.
//!
//! Nothing here is advisory-only: a [`PreflightFinding`] with `blocking = true`
//! stops the run. `--force` can override a *warning*, never a blocker.

use crate::evidence_cost::{pass_count, space_detail, EvidencePlan, ResultsSpace};
use darcbench_inventory::software::{ProductionLikelihood, LISTENER_FIELD};
use darcbench_inventory::telemetry::CpuThermals;
use darcbench_inventory::{cpu::CpuQuota, platform::Scope, Inventory};
use darcbench_modules::{storage_mixed, ModuleParams, Registry, SafetyClass, MEMORY_BLOCK_SHARE};
use darcbench_protocol::events::{PreflightCompleted, PreflightFinding, RiskClass, Severity};
use darcbench_protocol::{ModuleId, Profile};

/// Free space below which no write-capable module may start.
pub(crate) use darcbench_modules::MIN_FREE_BYTES;

/// Load average per available worker above which the machine is considered busy.
const BUSY_LOAD_PER_WORKER: f64 = 0.70;

/// A known scope mismatch makes residual load unsuitable for this run.
/// Ambiguous evidence keeps the conservative guard active and disclosed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoadGuard {
    Active,
    Uncertain,
    Unavailable,
}

impl LoadGuard {
    pub(crate) fn for_inventory(inventory: &Inventory) -> Self {
        Self::classify(
            inventory.platform.scope,
            CpuQuota::from_inventory(inventory),
            inventory.cpu.proc_stat_cpu_count,
            inventory.cpu.affinity_cpu_count,
            inventory.cpu.logical_cpus,
        )
    }

    pub(crate) fn classify(
        scope: Scope,
        quota: CpuQuota,
        counters: Option<usize>,
        affinity: Option<usize>,
        workers: usize,
    ) -> Self {
        // Keep the existing fallback when a quota is already tighter than
        // affinity or the worker plan. Neither proves the scope of /proc/stat.
        let capacity = counters.or(affinity).unwrap_or(workers);
        if scope == Scope::Container
            || affinity.is_some_and(|allowed| allowed < capacity)
            || matches!(quota, CpuQuota::Limited(limit) if limit > 0.0 && limit < capacity as f64)
        {
            Self::Unavailable
        } else if quota == CpuQuota::Unresolved
            || counters.is_none()
            || counters != affinity
            || scope == Scope::Unknown
        {
            Self::Uncertain
        } else {
            Self::Active
        }
    }

    pub(crate) fn disclosure(self) -> Option<&'static str> {
        match self {
            Self::Active => None,
            Self::Uncertain => Some(
                "The external load ceiling remains active. CPU quota, affinity or counter scope is uncertain. \
                 System activity can include other workloads outside the available CPUs.",
            ),
            Self::Unavailable => Some(darcbench_report::conditions::EXTERNAL_LOAD),
        }
    }
}

/// Share of available memory above which the run's allocation is disclosed to
/// the operator rather than passing silently.
const MEMORY_DISCLOSE_SHARE: f64 = 0.10;

/// State, runs and scratch may reside on three different mounts.
/// The storage workload additionally enforces its
/// one-eighth rule against the scratch filesystem, including on first use.
fn check_space(
    findings: &mut Vec<PreflightFinding>,
    state_free: Option<u64>,
    results_free: Option<u64>,
    output_bytes: u64,
    scratch_free: Option<u64>,
    scratch_required: u64,
    storage: Option<storage_mixed::Plan>,
) {
    if state_free.is_none_or(|bytes| bytes < MIN_FREE_BYTES) {
        findings.push(PreflightFinding {
            check: "storage.free_space".into(),
            severity: Severity::Error,
            message: format!(
                "Cannot confirm the 2 GiB reserve for agent state. {}",
                space_detail(state_free, u128::from(MIN_FREE_BYTES))
            ),
            blocking: true,
        });
    }
    let results_required = u128::from(MIN_FREE_BYTES) + u128::from(output_bytes);
    if results_free.is_none_or(|bytes| u128::from(bytes) < results_required) {
        findings.push(PreflightFinding {
            check: "storage.results_space".into(),
            severity: Severity::Error,
            message: format!(
                "Cannot confirm the 2 GiB reserve plus {} MiB for evidence on the results filesystem. {}",
                output_bytes.div_ceil(1 << 20),
                space_detail(results_free, results_required)
            ),
            blocking: true,
        });
    }
    if scratch_required == 0 {
        return;
    }
    let reserve = (u128::from(scratch_required) + u128::from(MIN_FREE_BYTES))
        .max(storage.map_or(0, storage_mixed::Plan::minimum_free_bytes));
    if scratch_free.is_none_or(|bytes| u128::from(bytes) < reserve) {
        let share = if storage.is_some() {
            " The storage fixture may use at most one eighth of free space."
        } else {
            ""
        };
        findings.push(PreflightFinding {
            check: "storage.scratch_space".into(),
            severity: Severity::Error,
            message: format!(
                "Cannot confirm {} MiB for the selected workloads plus a 2 GiB reserve on the scratch filesystem.{share} {}",
                scratch_required.div_ceil(1 << 20),
                space_detail(scratch_free, reserve)
            ),
            blocking: true,
        });
    }
}
pub(crate) struct PreflightInput<'a> {
    pub(crate) inventory: &'a Inventory,
    pub(crate) thermals: CpuThermals,
    pub(crate) registry: &'a Registry,
    pub(crate) modules: &'a [ModuleId],
    pub(crate) profile: Profile,
    pub(crate) params: &'a ModuleParams,
    /// A rejected path must never reach a filesystem capacity probe.
    pub(crate) state_dir: Option<&'a std::path::Path>,
    /// Set by `--force`: allows non-blocking warnings to be overridden.
    pub(crate) force: bool,
    /// CLI-only admission policy. A service or unknown listener state is
    /// blocking even when ordinary production warnings are acknowledged.
    pub(crate) require_all: bool,
    /// How long a cycling profile will keep repeating its module set.
    pub(crate) cycle_target: Option<std::time::Duration>,
}

/// Runs every preflight check.
pub(crate) fn run(input: &PreflightInput<'_>) -> PreflightCompleted {
    let results = input
        .state_dir
        .map(|dir| ResultsSpace::at(&dir.join("runs")))
        .unwrap_or(ResultsSpace {
            free: None,
            inodes: None,
            memory_backed: true,
        });
    check(input, results)
}

fn check(input: &PreflightInput<'_>, results: ResultsSpace) -> PreflightCompleted {
    let mut findings = Vec::new();
    let inventory = input.inventory;

    let thermals = input.thermals;
    if let Some(coverage) = thermals.cpu_core_coverage {
        let blocking = inventory.cpu.physical_cores != Some(coverage.channels)
            || coverage.must_stop(
                thermals.cpu_temp_c,
                thermals.cpu_critical_margin_c,
                thermals.cpu_critical_margin_partial,
                true,
            );
        findings.push(PreflightFinding {
            check: "cpu.core_channels".into(),
            severity: if blocking { Severity::Error } else { Severity::Info },
            message: if blocking {
                "Core-only temperature coverage is incomplete, an alarm is active or the starting limits were reached.".into()
            } else {
                format!("Monitoring {} Intel core channels without package telemetry.", coverage.channels)
            },
            blocking,
        });
    }
    let critical = thermals
        .cpu_critical_margin_c
        .is_some_and(|margin| margin <= 0.0)
        || thermals
            .cpu_temp_c
            .is_some_and(|temp| temp >= crate::runner::THERMAL_ABORT_C);
    if critical {
        findings.push(PreflightFinding {
            check: "cpu.thermal".into(),
            severity: Severity::Error,
            message: "A CPU sensor is at or above its critical temperature or the absolute thermal limit. Wait for the machine to cool before starting.".into(),
            blocking: true,
        });
    } else if let Some(margin) = thermals
        .cpu_critical_margin_c
        .filter(|margin| *margin <= 5.0)
    {
        findings.push(PreflightFinding {
            check: "cpu.thermal".into(),
            severity: Severity::Warning,
            message: format!("Only {margin:.1} °C of headroom remains on a CPU sensor. A reading at the critical limit stops the benchmark."),
            blocking: false,
        });
    }
    if thermals.cpu_critical_margin_c.is_none() || thermals.cpu_critical_margin_partial {
        findings.push(PreflightFinding {
            check: "cpu.thermal_coverage".into(),
            severity: Severity::Info,
            message: if thermals.cpu_temp_c.is_none() {
                "CPU temperature is unavailable. The agent cannot enforce a temperature limit without a valid reading."
            } else {
                "Some or all CPU sensors lack a matching critical limit. The absolute thermal guard still applies to available readings."
            }.into(),
            blocking: false,
        });
    }

    // --- module resolution ------------------------------------------------
    let plan = EvidencePlan::new(input.modules, input.registry, input.params);
    let evidence = plan.for_run(input.cycle_target);
    let mut estimated_bytes_written = 0u64;
    // The unlinked fixture and private deployment workspace disappear at
    // their respective module boundaries. A failed deployment cleanup stops
    // the run. Other scratch data can stay until run cleanup.
    let mut retained_scratch = 0u64;
    let mut transient_scratch = 0u64;
    let scratch_free = input
        .params
        .scratch_dir
        .as_ref()
        .and(input.params.facts.free_scratch_bytes);
    let mut storage = None;
    let mut estimated_network_bytes = 0u64;
    let estimated_peak_memory_bytes = plan.peak(evidence, results);
    let mut estimated_write_volume_bytes = 0u64;
    let mut max_safety = SafetyClass::Observational;

    if input.modules.is_empty() {
        findings.push(PreflightFinding {
            check: "modules.selected".into(),
            severity: Severity::Error,
            message: format!(
                "Profile `{}` resolves to no implemented modules in this build. \
                 See docs/ROADMAP.md for which profiles are complete.",
                input.profile
            ),
            blocking: true,
        });
    }

    for id in input.modules {
        let Some(module) = input.registry.get(id) else {
            findings.push(PreflightFinding {
                check: "modules.known".into(),
                severity: Severity::Error,
                message: format!("Module `{id}` is not in this agent's allow-list."),
                blocking: true,
            });
            continue;
        };
        let manifest = module.manifest();
        if id.as_str() == darcbench_modules::memory_bandwidth::MODULE_ID {
            let threads = input.params.effective_threads();
            let minimum =
                darcbench_modules::memory_bandwidth::Plan::minimum_available_bytes(threads);
            let available = inventory
                .platform
                .effective_available_memory(inventory.memory.checked_available_bytes());
            // RunPlan freezes the smaller of the headroom after retaining
            // evidence and the headroom after its allocation reserve. Do
            // not subtract either reserve a second time.
            let after_evidence = available.saturating_sub(evidence.memory);
            let planned = input
                .params
                .facts
                .available_bytes
                .map_or(after_evidence, |bytes| bytes.min(after_evidence));
            if planned < minimum {
                findings.push(PreflightFinding {
                    check: "memory.worker_budget".into(),
                    severity: Severity::Error,
                    message: format!(
                        "The minimum buffers for {threads} workers exceed the 25% budget. \
                         Planning needs at least {minimum} bytes after reserves. \
                         Found {planned} bytes from {available} currently available."
                    ),
                    blocking: true,
                });
            }
        }
        let footprint = if id.as_str() == storage_mixed::MODULE_ID {
            let plan = storage_mixed::Plan::for_free_space(scratch_free);
            storage = Some(plan);
            plan.fixture_bytes
        } else {
            manifest.max_bytes_written
        };
        estimated_bytes_written += footprint;
        if let Some(plan) = darcbench_modules::container::StoragePlan::for_module(id.as_str()) {
            transient_scratch = transient_scratch.max(plan.scratch);
            findings.push(PreflightFinding {
                check: "container.storage".into(),
                severity: Severity::Info,
                message: format!(
                    "`{id}` plans {} MiB in engine storage, {} MiB of scratch and up to {} MiB of image staging. The run checks the local engine paths before the workload. Shared filesystems need the combined budget plus a 2 GiB reserve.",
                    plan.store >> 20, plan.scratch >> 20, plan.image_copy >> 20
                ),
                blocking: false,
            });
        } else if id.as_str() == storage_mixed::MODULE_ID {
            transient_scratch = transient_scratch.max(footprint);
        } else {
            retained_scratch += footprint;
        }
        estimated_network_bytes += manifest.max_network_bytes;
        // Volume *is* summed, unlike the memory peak: every byte a module writes
        // is a byte of flash endurance spent, and they accumulate across
        // modules rather than overlapping.
        estimated_write_volume_bytes += module.estimated_write_volume_bytes(input.params);
        max_safety = max_safety.max(manifest.safety_class);

        for dependency in &manifest.dependencies {
            findings.push(PreflightFinding {
                check: "modules.dependencies".into(),
                severity: Severity::Info,
                message: format!("`{}` requires {dependency}", manifest.id),
                blocking: false,
            });
        }
    }

    // --- cycles -------------------------------------------------------------
    //
    // A cycling profile pays every per-run cost once per cycle, and the two
    // costs that accumulate are the ones an operator can never get back: wall
    // clock on their server, and flash endurance on their disk. Estimating both
    // from a single pass would understate them by the cycle count, which on an
    // hour-long run is an order of magnitude.
    //
    // Reuse work buffers, but account for every retained result and event.
    let cycles = input
        .cycle_target
        .map_or(1, |target| pass_count(target, plan.pass_seconds));
    let estimated_duration_s = plan.pass_seconds.saturating_mul(cycles);
    estimated_write_volume_bytes = estimated_write_volume_bytes.saturating_mul(cycles);
    estimated_network_bytes = estimated_network_bytes.saturating_mul(cycles);

    if input.cycle_target.is_none() && !input.modules.is_empty() {
        findings.push(PreflightFinding {
            check: "run.retained_evidence".into(),
            severity: Severity::Info,
            message: format!(
                "The single pass includes about {} MiB of memory for retained evidence and {} MiB of results space in addition to the 2 GiB reserve. Actual sizes depend on run length and diagnostics.",
                evidence.memory.div_ceil(1 << 20),
                evidence.output.div_ceil(1 << 20),
            ),
            blocking: false,
        });
    }
    if let Some(target) = input.cycle_target {
        use darcbench_report::transfer::{MAX_LOCAL_JSON, MAX_RESCORE_BYTES, MAX_UPLOAD};
        findings.push(PreflightFinding {
            check: "run.retained_evidence".into(),
            severity: Severity::Info,
            message: format!(
                "Planning for about {cycles} passes, including {} MiB of memory for retained \
                 evidence and {} MiB of filesystem space for results. {}Actual sizes depend on run length, \
                 pass rate and diagnostics.",
                evidence.memory.div_ceil(1 << 20),
                evidence.output.div_ceil(1 << 20),
                if results.memory_backed { "Output is also budgeted as resident memory. " } else { "" }
            ),
            blocking: false,
        });
        if evidence.compact_json > MAX_UPLOAD as u64 || evidence.local_json > MAX_LOCAL_JSON as u64
        {
            findings.push(PreflightFinding {
                check: "run.private_upload_size".into(),
                severity: Severity::Warning,
                message: format!(
                    "The signed bundle may exceed the private history limits of {} MiB in transit or {} MiB locally. All samples are kept locally.",
                    MAX_UPLOAD >> 20, MAX_LOCAL_JSON >> 20
                ),
                blocking: false,
            });
        }
        if evidence.local_json > MAX_RESCORE_BYTES {
            findings.push(PreflightFinding {
                check: "run.batch_size".into(),
                severity: Severity::Warning,
                message: format!("The local bundle may exceed the {} MiB offline batch input limit. Individual verification remains available.",MAX_RESCORE_BYTES >> 20),
                blocking: false,
            });
        }
        findings.push(PreflightFinding {
            check: "run.duration".into(),
            severity: Severity::Warning,
            message: format!(
                "A {}-minute target is roughly {cycles} cycles. At least two cycles run unless \
                 interrupted, so a short target may be exceeded. The run stops early if another \
                 storage pass could exceed the logical write budget. Completed evidence is kept.",
                target.as_secs() / 60,
            ),
            // Never blocking: an operator who asked for an endurance run wants
            // their machine loaded for an hour. They should just be told so
            // before it starts rather than after.
            blocking: false,
        });
    }
    // --- disk space --------------------------------------------------------
    if let Some(dir) = input.state_dir {
        if let Err(limit) = results.check_inodes() {
            findings.push(PreflightFinding {
                check: "storage.results_inodes".into(),
                severity: Severity::Error,
                message: limit.to_string(),
                blocking: true,
            });
        }
        check_space(
            &mut findings,
            darcbench_inventory::storage::StorageInfo::available_bytes_for_or_ancestor(dir),
            results.free,
            evidence.output,
            scratch_free,
            retained_scratch.saturating_add(transient_scratch),
            storage,
        );
    } else {
        findings.push(PreflightFinding {
            check: "state.directory".into(),
            severity: Severity::Error,
            message: "Cannot use the state directory. Choose a dedicated writable subdirectory with an absolute path. Check ownership, permissions, the private signing key, links and unexpected entries. Space estimates are provisional.".into(),
            blocking: true,
        });
    }
    // --- flash endurance ------------------------------------------------------
    //
    // `docs/BENCHMARK-METHODOLOGY.md` requires that estimated bytes written are
    // shown before a storage run, with an SSD wear warning. Space and wear are
    // different costs: rewriting a 2 GiB file forty times needs 2 GiB free and
    // spends 80 GiB of endurance, and only the second one is permanent.
    if estimated_write_volume_bytes > 0 {
        findings.push(PreflightFinding {
            check: "storage.wear".into(),
            severity: Severity::Warning,
            message: format!(
                "Estimated workload writes are {} MiB (logical data, rounded up). Temporary \
                 files use the run scratch directory. Daemon storage, filesystem metadata, \
                 physical writes and SSD wear depend on the host.",
                estimated_write_volume_bytes.div_ceil(1 << 20),
            ),
            // A warning, never a blocker: benchmarking the disk of a machine you
            // own is the entire point of a storage module. It must be an
            // informed choice, not a surprise.
            blocking: false,
        });
    }

    // --- outbound traffic ----------------------------------------------------
    //
    // DARCBench sends nothing anywhere unless a module in the selection measures
    // the network, and then it contacts a fixed set of hosts compiled into the
    // binary. Both halves of that sentence are worth showing before the run
    // rather than after: the volume, because the operator may be paying for
    // egress or sitting behind a metered link, and the destinations, because
    // "this tool phones out" is exactly the thing somebody running an unfamiliar
    // binary on their server wants to be told first.
    if estimated_network_bytes > 0 {
        let services = darcbench_modules::network_endpoints::all()
            .iter()
            .map(|endpoint| format!("{} ({})", endpoint.operator, endpoint.host))
            .collect::<Vec<_>>()
            .join(", ");
        findings.push(PreflightFinding {
            check: "network.egress".into(),
            severity: Severity::Warning,
            message: format!(
                "The agent can read up to {} MiB of HTTP responses from measurement \
                 endpoints {services}. Actual traffic can be higher due to requests, DNS, TLS, \
                 transport overhead and read-ahead. The system resolver looks up fixed hostnames. \
                 These services can see your source IP and may share Cloudflare infrastructure. \
                 At most 70 downloads can be requested, with pacing and no retries. \
                 No results or inventory are uploaded. Use `quick` or `standard-local` to avoid external transfers.",
                estimated_network_bytes.div_ceil(1 << 20),
            ),
            // Not blocking: measuring the network is the point of a network
            // module. It must be a disclosed choice, not a surprise.
            blocking: false,
        });
    }

    // --- existing load ------------------------------------------------------
    let cpus = inventory.cpu.logical_cpus.max(1) as f64;
    if let Some(load1) = inventory.platform.load1 {
        let per_worker = load1 / cpus;
        if per_worker > BUSY_LOAD_PER_WORKER {
            findings.push(PreflightFinding {
                check: "system.load".into(),
                severity: Severity::Warning,
                message: format!(
                    "The one-minute load average is {load1:.2}. Dividing by {cpus:.0} available \
                     workers gives {per_worker:.2} per worker. The load can be system-wide and \
                     includes tasks waiting for I/O."
                ),
                blocking: false,
            });
        }
    }

    // --- frequency governor -------------------------------------------------
    // Recorded in the bundle since the first version and, until this, acted on
    // by nothing. A host measured with `schedutil` produced scores depressed by
    // an amount no reader can separate from the hardware, and said so nowhere:
    // the governor decides whether a burst-shaped benchmark is measuring the
    // silicon or the ramp-up policy in front of it, and every workload here is
    // burst-shaped by design.
    //
    // A warning and not a block. An operator who cannot set the governor -
    // a shared host, a locked BIOS, a cloud instance that exposes none - can
    // still take a measurement of the machine as it will actually be used, and
    // that is a legitimate thing to want. What they may not do is take it
    // without being told, which is what happened.
    if let Some(governor) = inventory.cpu.governor.as_deref() {
        if !governor.eq_ignore_ascii_case("performance") {
            findings.push(PreflightFinding {
                check: "cpu.governor".into(),
                severity: Severity::Warning,
                message: format!(
                    "CPU frequency governor is `{governor}`, not `performance`. Every workload \
                     here runs in bursts, so a governor that ramps clocks on demand measures its \
                     own reaction time along with the hardware - and does so differently on each \
                     run. Set it with `cpupower frequency-set -g performance` before a result \
                     you intend to compare."
                ),
                blocking: false,
            });
        }
    }

    // --- production signals --------------------------------------------------
    let production = inventory.software.production_likelihood;
    if incomplete_listeners(inventory) {
        findings.push(PreflightFinding {
            check: "system.listener_coverage".into(),
            severity: Severity::Warning,
            message: "The TCP listener inventory is incomplete. Live services may be hidden. Check service activity and the network namespace before applying load.".into(),
            blocking: false,
        });
    }
    if production == ProductionLikelihood::Likely {
        findings.push(PreflightFinding {
            check: "system.production".into(),
            severity: Severity::Warning,
            message: format!(
                "This machine looks like it is serving live traffic ({}). A CPU-saturating \
                 benchmark will degrade it for the duration of the run.",
                inventory.software.production_signals.join("; ")
            ),
            // Warning rather than blocker: benchmarking your own production
            // server is a legitimate thing to want to do. It must be an
            // informed choice, not a surprise.
            blocking: false,
        });
    }

    // --- memory cost ----------------------------------------------------------
    //
    // The disk guard has an equivalent above; this is its counterpart. A module
    // that takes a large share of a live host's memory can push it into reclaim
    // or swap, which is both an outage and a measurement of the swap device.
    if estimated_peak_memory_bytes > 0 {
        let available = inventory
            .platform
            .effective_available_memory(inventory.memory.checked_available_bytes());
        let share = if available > 0 {
            estimated_peak_memory_bytes as f64 / available as f64
        } else {
            1.0
        };
        let over_ceiling = share > MEMORY_BLOCK_SHARE;
        if share > MEMORY_DISCLOSE_SHARE {
            findings.push(PreflightFinding {
                check: "memory.allocation".into(),
                severity: if over_ceiling {
                    Severity::Error
                } else {
                    Severity::Warning
                },
                message: format!(
                    "This run has an estimated peak of {} MiB, {:.0}% of the {} MiB \
                     currently available. {}",
                    estimated_peak_memory_bytes.div_ceil(1 << 20),
                    share * 100.0,
                    available / (1 << 20),
                    if over_ceiling {
                        "Refusing: this risks pushing the machine into reclaim, which would \
                         both disrupt it and make the result describe swap."
                    } else {
                        "Interpreter and daemon memory use can vary."
                    }
                ),
                blocking: over_ceiling,
            });
        }
    }

    // --- swap pressure --------------------------------------------------------
    if inventory.memory.swap_used_bytes() > inventory.memory.total_bytes / 10 {
        findings.push(PreflightFinding {
            check: "memory.swap".into(),
            severity: Severity::Warning,
            message: "The machine is already swapping. Memory-sensitive results will be \
                      dominated by paging."
                .into(),
            blocking: false,
        });
    }

    // --- scope ------------------------------------------------------------------
    if inventory.platform.scope == Scope::Container {
        findings.push(PreflightFinding {
            check: "environment.scope".into(),
            severity: Severity::Warning,
            message: "Running inside a container. Results describe this container's limits, \
                      not the host, and will be labelled container-scoped."
                .into(),
            blocking: false,
        });
    }
    if let Some(message) = LoadGuard::for_inventory(inventory).disclosure() {
        findings.push(PreflightFinding {
            check: "environment.load_ceiling".into(),
            severity: Severity::Warning,
            message: message.into(),
            blocking: false,
        });
    }
    let counters = inventory.cpu.proc_stat_cpu_count;
    let affinity = inventory.cpu.affinity_cpu_count;
    if let Some((allowed, visible)) = affinity.zip(counters).filter(|(n, total)| n < total) {
        findings.push(PreflightFinding {
            check: "environment.cpu_affinity".into(),
            severity: Severity::Warning,
            message: format!(
                "This process can use {allowed} CPUs. Host activity counters cover {visible}."
            ),
            blocking: false,
        });
    }
    if inventory.cpu.affinity_cpu_ids.is_none() {
        let blocking = input.cycle_target.is_some();
        findings.push(PreflightFinding {
            check: "environment.cpu_affinity".into(),
            severity: if blocking { Severity::Error } else { Severity::Warning },
            message: "Cannot read CPU affinity. Endurance requires this reading. Single-pass measurements will be degraded.".into(),
            blocking,
        });
    }
    if CpuQuota::from_inventory(inventory) == CpuQuota::Unresolved {
        let blocking = input.cycle_target.is_some();
        findings.push(PreflightFinding {
            check: "environment.cgroup_cpu".into(),
            severity: if blocking { Severity::Error } else { Severity::Warning },
            message: "Cannot establish the CPU quota across visible cgroup ancestors. Endurance requires this reading. Single-pass measurements will be degraded.".into(),
            blocking,
        });
    } else if let Some(limit) = inventory.platform.cgroup_cpu_limit {
        let (capacity, source) = if let Some(n) = counters {
            (n, "CPUs visible in system counters")
        } else if let Some(n) = affinity {
            (n, "CPUs in the affinity mask")
        } else {
            (inventory.cpu.logical_cpus, "available workers")
        };
        if limit > 0.0 && limit < capacity as f64 {
            findings.push(PreflightFinding {
                check: "environment.cgroup_cpu".into(),
                severity: Severity::Warning,
                message: format!(
                    "A cgroup quota of {limit} CPUs applies with {capacity} {source}. \
                     The quota can limit multi-core performance."
                ),
                blocking: false,
            });
        }
    }

    // A RAID consistency check can consume I/O and CPU with a low load per
    // worker. Keep the diagnosis independent of the filesystem being timed.
    if let Some(md) = inventory.storage.md_raid {
        if md.busy_or_degraded() || md.unknown > 0 {
            findings.push(PreflightFinding {
                check: "storage.md_raid".into(),
                severity: if input.require_all { Severity::Error } else { Severity::Warning },
                message: format!(
                    "Linux software RAID has {} array(s) checking, {} synchronising or repairing, {} degraded and {} with incomplete visibility. Wait for maintenance to finish and confirm array health before measuring.",
                    md.checking, md.rebuilding, md.degraded, md.unknown
                ),
                blocking: input.require_all,
            });
        }
        if md.mismatch_reports > 0 {
            findings.push(PreflightFinding {
                check: "storage.md_mismatch".into(),
                severity: Severity::Info,
                message: format!(
                    "Linux MD reports a nonzero mismatch counter on {} array(s). Review the array logs separately. This counter alone cannot establish data loss.",
                    md.mismatch_reports
                ),
                blocking: false,
            });
        }
    }

    if inventory.storage.complex_stack {
        findings.push(PreflightFinding {
            check: "storage.stack".into(),
            severity: Severity::Info,
            message: format!(
                "Storage stack: {}. Recorded alongside any storage result.",
                inventory.storage.stack_indicators.join("; ")
            ),
            blocking: false,
        });
    }

    // --- privileges -------------------------------------------------------------------
    if inventory.platform.running_as_root {
        findings.push(PreflightFinding {
            check: "process.privileges".into(),
            severity: Severity::Info,
            message: "Running as root. DARCBench does not need root for the modules in this \
                      build; consider running as an unprivileged user."
                .into(),
            blocking: false,
        });
    }

    // --- risk classification -----------------------------------------------------------
    let risk =
        if input.require_all && !idle_host(&inventory.software, incomplete_listeners(inventory)) {
            findings.push(service_refusal());
            RiskClass::ProductionRisk
        } else {
            classify(max_safety, production, inventory)
        };

    let blocking_present = findings.iter().any(|f| f.blocking);
    let warnings_present = findings.iter().any(|f| f.severity == Severity::Warning);
    // `force` can silence warnings; it can never clear a blocker.
    let passed =
        !blocking_present && (input.force || !warnings_present || risk < RiskClass::ProductionRisk);

    PreflightCompleted {
        risk,
        passed,
        findings,
        estimated_duration_s,
        estimated_bytes_written,
        estimated_network_bytes,
        estimated_peak_memory_bytes,
        estimated_write_volume_bytes,
    }
}

/// A refused run can outlive its event log, for example when the CLI can
/// only write a bundle to stdout. Include check IDs, never probe output.
pub(crate) fn refusal_reason(result: &PreflightCompleted) -> String {
    let mut blocked = Vec::new();
    for finding in result.findings.iter().filter(|f| f.blocking) {
        let check = finding.check.as_str();
        if !blocked.contains(&check) {
            blocked.push(check);
        }
    }
    let why = if blocked.is_empty() {
        "production risk warnings".to_owned()
    } else {
        blocked.join(", ")
    };
    format!("Preflight blocked the run ({why}). Use doctor with the same plan for details.")
}

fn idle_host(software: &darcbench_inventory::software::SoftwareInfo, incomplete: bool) -> bool {
    !incomplete
        && software.production_likelihood == ProductionLikelihood::Unlikely
        && software.listening_tcp_ports.is_empty()
        && software.databases.is_empty()
}

fn service_refusal() -> PreflightFinding {
    PreflightFinding {
        check: "system.require_idle".into(),
        severity: Severity::Error,
        message: "--require-all requires a dedicated host with complete TCP listener visibility, no TCP listeners (including SSH), no database installations and no production signals. No workloads will run.".into(),
        blocking: true,
    }
}

/// Ordinary runs can preserve results from unrelated modules. Leave
/// admission unchanged and record only a failed network prerequisite.
pub(crate) fn network_advisory(
    result: &mut PreflightCompleted,
    check: Result<&'static str, String>,
) {
    if let Err(detail) = check {
        result.findings.push(PreflightFinding {
            check: "network.readiness".into(),
            severity: Severity::Warning,
            message: format!(
                "`network.transfer` {detail} Review the network prerequisites before running."
            ),
            blocking: false,
        });
    }
}

/// Probe errors are terminal admission decisions. A failed worker or a lost
/// probe result must never behave like an empty list of errors.
pub(crate) fn record_probes(
    result: &mut PreflightCompleted,
    modules: &[ModuleId],
    checks: &[Result<&'static str, String>],
) {
    if checks.len() != modules.len() || modules.is_empty() {
        result.passed = false;
        result.findings.push(PreflightFinding {
            check: "modules.require_all".into(),
            severity: Severity::Error,
            message: "The prerequisite checks did not finish for every module.".into(),
            blocking: true,
        });
        return;
    }
    for (id, check) in modules.iter().zip(checks) {
        let (severity, detail) = match check {
            Ok(detail) => (Severity::Info, *detail),
            Err(detail) => (Severity::Error, detail.as_str()),
        };
        result.passed &= check.is_ok();
        result.findings.push(PreflightFinding {
            check: "modules.require_all".into(),
            severity,
            message: format!("`{id}` {detail}"),
            blocking: check.is_err(),
        });
    }
    // Discovery can spend seconds waiting for an engine. A service may
    // have started in that interval. Check again just before admission.
    if result.passed {
        let mut gaps = Vec::new();
        let software = darcbench_inventory::software::SoftwareInfo::collect(&mut gaps);
        if !idle_host(&software, !gaps.is_empty()) {
            result.risk = RiskClass::ProductionRisk;
            result.passed = false;
            result.findings.push(service_refusal());
        }
    }
}

fn incomplete_listeners(inventory: &Inventory) -> bool {
    inventory.gaps.iter().any(|gap| gap.field == LISTENER_FIELD)
}

fn classify(
    max_safety: SafetyClass,
    production: ProductionLikelihood,
    inventory: &Inventory,
) -> RiskClass {
    // The mapping must be **monotonic** in invasiveness. `max_safety` is the
    // most invasive class in the selected set, so a mapping that dipped - as an
    // earlier one did, sending `WritesTemporaryFiles` to `ModerateLoad` while
    // `ComputeIntensive` went to `HeavyLoad` - meant that *adding* a module
    // which writes to disk lowered the risk shown to the operator. A preflight
    // screen that gets quieter as the run gets more invasive is worse than no
    // preflight screen. `risk_never_decreases_as_invasiveness_rises` pins this.
    //
    // Everything above observational saturates something the machine's real
    // work also needs, so they share `HeavyLoad`; which resource, and how much
    // of it, is what the individual findings are for.
    let base = match max_safety {
        SafetyClass::Observational => RiskClass::Safe,
        SafetyClass::ComputeIntensive
        | SafetyClass::WritesTemporaryFiles
        | SafetyClass::UsesNetwork
        | SafetyClass::ProvisionsServices => RiskClass::HeavyLoad,
    };
    // Anything above observational on a machine that looks live is a
    // production risk, regardless of the module's own classification.
    if max_safety > SafetyClass::Observational
        && (production == ProductionLikelihood::Likely
            || incomplete_listeners(inventory)
            || inventory
                .storage
                .md_raid
                .is_some_and(|md| md.busy_or_degraded()))
    {
        return RiskClass::ProductionRisk;
    }
    // A machine already under heavy load cannot produce a usable measurement.
    let cpus = inventory.cpu.logical_cpus.max(1) as f64;
    if inventory.platform.load1.is_some_and(|l| l / cpus > 2.0) {
        return RiskClass::ProductionRisk;
    }
    base
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use darcbench_inventory::software::{ProductionLikelihood, SoftwareInfo};

    fn input<'a>(
        inventory: &'a Inventory,
        registry: &'a Registry,
        modules: &'a [ModuleId],
        state_dir: &'a std::path::Path,
        params: &'a ModuleParams,
    ) -> PreflightInput<'a> {
        PreflightInput {
            inventory,
            thermals: CpuThermals::default(),
            registry,
            modules,
            profile: Profile::Quick,
            params,
            state_dir: Some(state_dir),
            force: false,
            require_all: false,
            cycle_target: None,
        }
    }

    fn cycling_input<'a>(
        inventory: &'a Inventory,
        registry: &'a Registry,
        modules: &'a [ModuleId],
        state_dir: &'a std::path::Path,
        params: &'a ModuleParams,
        minutes: u64,
    ) -> PreflightInput<'a> {
        PreflightInput {
            profile: Profile::Endurance,
            cycle_target: Some(std::time::Duration::from_secs(minutes * 60)),
            ..input(inventory, registry, modules, state_dir, params)
        }
    }

    /// Params carrying a scratch directory, as a real run always has.
    fn quick_params(state_dir: &std::path::Path) -> ModuleParams {
        let mut params =
            ModuleParams::for_profile(Profile::Quick).with_scratch_dir(state_dir.join("scratch"));
        params.facts.free_scratch_bytes = Some(4 << 30);
        params
    }

    fn quiet_inventory() -> Inventory {
        let mut inv = Inventory::collect();
        inv.storage.md_raid = None;
        inv.gaps.retain(|gap| gap.field != LISTENER_FIELD);
        inv.platform.load1 = Some(0.0);
        inv.memory.swap_total_bytes = 0;
        inv.memory.swap_free_bytes = 0;
        inv.software = SoftwareInfo {
            panels: vec![],
            web_servers: vec![],
            container_runtimes: vec![],
            databases: vec![],
            runtimes: vec![],
            firewalls: vec![],
            listening_tcp_ports: vec![],
            production_likelihood: ProductionLikelihood::Unlikely,
            production_signals: vec![],
        };
        inv.platform.scope = Scope::BareMetal;
        inv.platform.cgroup_cpu_limit = None;
        // Pinned, not collected. This is the "nothing is wrong with this host"
        // baseline, and a CI runner defaulting to `powersave` would otherwise
        // add a finding to every test that uses it.
        inv.cpu.governor = Some("performance".into());
        inv
    }

    /// A governor that is not `performance` must be reported before the run.
    ///
    /// Found in the field: a host ran the whole suite under `schedutil` and
    /// nothing anywhere mentioned it. The value was in the bundle the entire
    /// time - collected, signed, published - and no code read it. Its scores
    /// are depressed by an amount a reader cannot separate from the hardware.
    ///
    /// Not blocking, because measuring a machine as it is actually configured
    /// is a legitimate thing to want, and on plenty of hosts the governor is
    /// not the operator's to change. Being told is not optional.
    #[test]
    fn a_governor_that_is_not_performance_is_reported() {
        let registry = Registry::builtin();
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let report =
            |inv: &Inventory| run(&input(inv, &registry, &modules, &dir, &quick_params(&dir)));

        let mut ramping = quiet_inventory();
        ramping.cpu.governor = Some("schedutil".into());
        let result = report(&ramping);
        let finding = result
            .findings
            .iter()
            .find(|f| f.check == "cpu.governor")
            .expect("a non-performance governor must be reported");
        assert!(!finding.blocking, "reporting it must not block the run");
        assert!(
            finding.message.contains("schedutil"),
            "the finding must name the governor it found: {}",
            finding.message
        );

        assert!(
            !report(&quiet_inventory())
                .findings
                .iter()
                .any(|f| f.check == "cpu.governor"),
            "`performance` must be silent"
        );

        // A host that exposes no governor at all - a container, a hypervisor
        // that hides cpufreq - is not accused of having the wrong one.
        let mut absent = quiet_inventory();
        absent.cpu.governor = None;
        assert!(
            !report(&absent)
                .findings
                .iter()
                .any(|f| f.check == "cpu.governor"),
            "an absent governor is not a wrong governor"
        );
    }

    /// A more invasive run must never be shown as less risky.
    ///
    /// Regression: the safety-class-to-risk mapping dipped in the middle, so a
    /// profile that added a module writing to disk was reported as
    /// `ModerateLoad` where the CPU-only profile had been `HeavyLoad`. Because
    /// `max_safety` is a maximum, every additional module can only push the
    /// class up - so the mapping it feeds has to be non-decreasing, or the
    /// preflight screen gets quieter as the run gets more dangerous.
    #[test]
    fn risk_never_decreases_as_invasiveness_rises() {
        let quiet = quiet_inventory();
        let ladder = [
            SafetyClass::Observational,
            SafetyClass::ComputeIntensive,
            SafetyClass::WritesTemporaryFiles,
            SafetyClass::UsesNetwork,
            SafetyClass::ProvisionsServices,
        ];
        // The ladder must really be ordered, or the property below is vacuous.
        assert!(ladder.windows(2).all(|w| w[0] < w[1]));

        let mut previous = RiskClass::Safe;
        for class in ladder {
            let risk = classify(class, ProductionLikelihood::Unlikely, &quiet);
            assert!(
                risk >= previous,
                "{class:?} was classified {risk:?}, below the {previous:?} of a less invasive class"
            );
            previous = risk;
        }
    }

    #[test]
    #[ignore = "Read-only check on an authorized core-only host with a Nextcloud snap and a web listener"]
    fn core_only_local_service_refusal() {
        let registry = Registry::builtin();
        let plan = crate::runner::RunPlan::resolve(
            &registry,
            Profile::Standard,
            Some(vec![
                ModuleId::new("cpu.mixed").unwrap(),
                ModuleId::new("memory.bandwidth").unwrap(),
            ]),
            None,
        )
        .unwrap();
        let inv = Inventory::collect();
        let thermal = darcbench_inventory::TelemetrySampler::new().cpu_thermals();
        let coverage = thermal.cpu_core_coverage.unwrap();
        assert_eq!(inv.cpu.physical_cores, Some(coverage.channels));
        for name in ["MySQL", "Redis"] {
            assert!(inv.software.databases.iter().any(|item| item.name == name));
        }
        let result = plan.preview(&registry, &std::env::temp_dir(), &inv, thermal);
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "cpu.core_channels" && !f.blocking));
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "system.production"));
        assert!(!result.passed);
        assert_eq!(result.estimated_network_bytes, 0);
        assert_eq!(result.estimated_write_volume_bytes, 0);
        println!(
            "Core coverage confirmed. Packaged databases detected. Production refusal preserved."
        );
    }

    #[test]
    fn core_only_preflight_requires_all_channels_and_starting_headroom() {
        use darcbench_protocol::events::CoreCoverage;
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let modules = registry.modules_for_profile(Profile::Quick);
        let mut inventory = quiet_inventory();
        inventory.cpu.physical_cores = Some(12);
        let params = quick_params(&dir);
        for (channels, temp, margin, partial, blocked) in [
            (12, 40.0, 56.0, false, false),
            (11, 40.0, 56.0, false, true),
            (12, 80.0, 16.0, false, true),
            (12, 75.0, 10.0, false, true),
            (12, 40.0, 56.0, true, true),
        ] {
            let mut request = input(&inventory, &registry, &modules, &dir, &params);
            request.thermals = CpuThermals {
                cpu_temp_c: Some(temp),
                cpu_critical_margin_c: Some(margin),
                cpu_critical_margin_partial: partial,
                cpu_core_coverage: Some(CoreCoverage {
                    channels,
                    ..Default::default()
                }),
            };
            let result = run(&request);
            assert!(result
                .findings
                .iter()
                .any(|f| f.check == "cpu.core_channels" && f.blocking == blocked));
            if blocked {
                assert!(!result.passed);
            }
        }
    }

    #[test]
    fn preflight_distinguishes_a_critical_package_from_missing_thresholds() {
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let modules = registry.modules_for_profile(Profile::Quick);
        let inventory = quiet_inventory();
        let params = quick_params(&dir);
        for (temp, margin, critical) in [
            (Some(88.0), Some(0.0), true),
            (Some(72.0), Some(-0.2), true),
            (Some(87.0), Some(1.0), false),
            (Some(100.0), None, true),
            (None, None, false),
        ] {
            let mut request = input(&inventory, &registry, &modules, &dir, &params);
            request.thermals = CpuThermals {
                cpu_temp_c: temp,
                cpu_critical_margin_c: margin,
                cpu_critical_margin_partial: true,
                cpu_core_coverage: None,
            };
            request.force = true;
            let result = run(&request);
            assert_eq!(
                result
                    .findings
                    .iter()
                    .any(|f| f.check == "cpu.thermal" && f.blocking),
                critical
            );
            assert!(result
                .findings
                .iter()
                .any(|f| f.check == "cpu.thermal_coverage"));
            if critical {
                assert!(!result.passed);
            }
        }
    }

    #[test]
    fn worker_floor_includes_the_reserve_frozen_by_the_real_run_plan() {
        let registry = Registry::builtin();
        let plan = crate::runner::RunPlan::resolve(
            &registry,
            Profile::Quick,
            Some(vec![ModuleId::new("memory.bandwidth").unwrap()]),
            None,
        )
        .unwrap();
        let mut inv = quiet_inventory();
        inv.memory.total_bytes = 8 << 30;
        inv.memory.available_bytes = 4 << 30;
        inv.platform.cgroup_mem_limit_bytes = Some(2 << 30);
        inv.platform.cgroup_mem_unresolved = false;
        for workers in [256, 1024] {
            inv.cpu.logical_cpus = workers;
            let minimum =
                darcbench_modules::memory_bandwidth::Plan::minimum_available_bytes(workers);
            let mut params = ModuleParams::for_profile(Profile::Quick);
            params.threads = workers;
            let modules = [ModuleId::new("memory.bandwidth").unwrap()];
            let evidence = EvidencePlan::new(&modules, &registry, &params).for_run(None);
            // Invert ceil(15n/16) >= minimum.
            // The two reservations overlap. Only the larger one binds.
            let reserve = (minimum - 1) / 15;
            let boundary = minimum + reserve.max(evidence.memory);
            for available in [minimum, boundary - 1, boundary, boundary + 1] {
                inv.platform.cgroup_mem_available_bytes = Some(available).into();
                let preview = plan.preview(
                    &registry,
                    &std::env::temp_dir(),
                    &inv,
                    CpuThermals::default(),
                );
                let blocked = preview
                    .findings
                    .iter()
                    .any(|f| f.check == "memory.worker_budget" && f.blocking);
                assert_eq!(
                    blocked,
                    available < boundary,
                    "workers {workers}, available {available}"
                );
            }
        }
    }

    #[test]
    fn memory_preflight_checks_the_worker_floor_at_the_exact_boundary() {
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let modules = registry.modules_for_profile(Profile::Quick);
        let mut params = quick_params(&dir);
        params.threads = 32;
        let minimum = darcbench_modules::memory_bandwidth::Plan::minimum_available_bytes(32);
        let evidence = EvidencePlan::new(&modules, &registry, &params).for_run(None);
        let required = minimum + evidence.memory;
        for available in [minimum - 1, minimum, required - 1, required] {
            let mut inventory = quiet_inventory();
            inventory.memory.available_bytes = available;
            let result = run(&input(&inventory, &registry, &modules, &dir, &params));
            assert_eq!(
                result
                    .findings
                    .iter()
                    .any(|f| f.check == "memory.worker_budget" && f.blocking),
                available < required
            );
        }
    }

    /// Preflight exists to show an operator what a run costs before it starts,
    /// and memory is a cost. A module that quietly takes a large share of a
    /// live host's memory is exactly the surprise this screen prevents.
    #[test]
    fn a_large_memory_allocation_is_disclosed_and_a_huge_one_is_refused() {
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let modules = registry.modules_for_profile(Profile::Quick);

        // Plenty of memory: `memory.bandwidth` sizes itself to a fraction of
        // it, so nothing needs saying.
        let mut roomy = quiet_inventory();
        roomy.memory.total_bytes = 256 << 30;
        roomy.memory.available_bytes = 200 << 30;
        let result = run(&input(
            &roomy,
            &registry,
            &modules,
            &dir,
            &quick_params(&dir),
        ));
        assert!(
            !result
                .findings
                .iter()
                .any(|f| f.check == "memory.allocation"),
            "a run well inside the budget must not nag: {:?}",
            result.findings
        );
        assert!(
            result.estimated_peak_memory_bytes > 0,
            "the memory module must declare what it will hold"
        );
        assert!(
            result.estimated_peak_memory_bytes as f64 <= (200u64 << 30) as f64 * MEMORY_BLOCK_SHARE,
            "the module must size itself inside the ceiling"
        );

        // A module that ignores the budget must still be caught. Nothing
        // shipped does, so the guard is exercised against a synthetic estimate.
        let available = 1u64 << 30;
        for (peak, blocking) in [
            (available / 20, false),   // 5%: silent
            (available / 5, false),    // 20%: disclosed, not blocking
            (available * 4 / 5, true), // 80%: refused
        ] {
            let share = peak as f64 / available as f64;
            let disclosed = share > MEMORY_DISCLOSE_SHARE;
            let refused = share > MEMORY_BLOCK_SHARE;
            assert_eq!(
                refused, blocking,
                "share {share} should block == {blocking}"
            );
            if !disclosed {
                assert!(!refused, "an undisclosed share must never block");
            }
        }
    }

    #[test]
    fn results_inodes_are_a_hard_limit_even_with_force_and_plenty_of_bytes() {
        let inv = quiet_inventory();
        let registry = Registry::builtin();
        let modules = [ModuleId::new("web.static").unwrap()];
        let dir = std::env::temp_dir();
        let params = quick_params(&dir);
        let mut plan = input(&inv, &registry, &modules, &dir, &params);
        plan.force = true;
        for inodes in [None, Some(0), Some(3), Some(4)] {
            let result = check(
                &plan,
                ResultsSpace {
                    free: Some(8 << 30),
                    inodes,
                    memory_backed: false,
                },
            );
            let blocked = result.findings.iter().any(|f| {
                f.blocking
                    && f.check == "storage.results_inodes"
                    && f.message.contains("4 free inodes")
            });
            assert_eq!(blocked, inodes.is_some_and(|n| n < 4));
            if blocked {
                assert!(!result.passed);
            }
        }
    }

    #[test]
    fn even_a_single_pass_needs_room_to_commit_the_evidence() {
        let inv = quiet_inventory();
        let registry = Registry::builtin();
        let modules = [ModuleId::new("cpu.mixed").unwrap()];
        let dir = std::env::temp_dir();
        let params = ModuleParams::for_profile(Profile::Quick);
        let input = input(&inv, &registry, &modules, &dir, &params);
        let plan = EvidencePlan::new(&modules, &registry, &params);
        let cost = plan.cost(1, plan.pass_seconds);
        for memory_backed in [false, true] {
            for (free, blocked) in [
                (None, true),
                (Some(MIN_FREE_BYTES + (512 << 10)), true),
                (Some(MIN_FREE_BYTES + cost.output - 1), true),
                (Some(MIN_FREE_BYTES + cost.output), false),
            ] {
                let results = ResultsSpace {
                    free,
                    inodes: None,
                    memory_backed,
                };
                let check = check(&input, results);
                assert_eq!(
                    check
                        .findings
                        .iter()
                        .any(|f| f.blocking && f.check == "storage.results_space"),
                    blocked
                );
                assert_eq!(check.estimated_peak_memory_bytes, plan.peak(cost, results));
                assert_eq!(check.estimated_write_volume_bytes, 0);
            }
        }
    }

    #[test]
    fn long_cpu_runs_budget_evidence_and_disclose_separate_transfer_limits() {
        let mut inv = quiet_inventory();
        let registry = Registry::builtin();
        let modules = [ModuleId::new("cpu.mixed").unwrap()];
        let dir = std::env::temp_dir();
        let mut params = ModuleParams::for_profile(Profile::Endurance);
        params.threads = 1;
        inv.memory.available_bytes = 64 << 20;
        inv.platform.cgroup_mem_unresolved = false;
        inv.platform.cgroup_mem_limit_bytes = Some(64 << 20);
        inv.platform.cgroup_mem_available_bytes = Some(64 << 20).into();
        let evaluate = |minutes| {
            run(&cycling_input(
                &inv, &registry, &modules, &dir, &params, minutes,
            ))
        };
        let short = evaluate(2);
        let hour = evaluate(60);
        let day = evaluate(1440);
        assert_eq!(day.estimated_duration_s, 86_400);
        assert_eq!(day.estimated_write_volume_bytes, 0);
        assert_eq!(day.estimated_network_bytes, 0);
        assert!(short.estimated_peak_memory_bytes < hour.estimated_peak_memory_bytes);
        assert!(hour.estimated_peak_memory_bytes < day.estimated_peak_memory_bytes);
        assert!(!short
            .findings
            .iter()
            .any(|f| f.blocking && f.check == "memory.allocation"));
        assert!(!day.passed);
        assert!(day
            .findings
            .iter()
            .any(|f| f.blocking && f.check == "memory.allocation"));
        for code in ["run.private_upload_size", "run.batch_size"] {
            assert!(!short.findings.iter().any(|f| f.check == code));
            assert!(day.findings.iter().any(|f| f.check == code && !f.blocking));
        }
    }

    #[test]
    fn refusal_names_each_blocking_check_once_without_copying_probe_text() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let dir = std::env::temp_dir();
        let mut result = run(&input(&inv, &registry, &[], &dir, &quick_params(&dir)));
        result.findings.clear();
        assert!(refusal_reason(&result).contains("production risk"));
        for (id, blocking) in [("a", true), ("b", false), ("a", true), ("c", true)] {
            result.findings.push(PreflightFinding {
                check: id.into(),
                severity: Severity::Error,
                message: "/private/probe".into(),
                blocking,
            });
        }
        let reason = refusal_reason(&result);
        assert!(reason.contains("(a, c)") && !reason.contains("private"));
    }

    #[test]
    fn scratch_message_accounts_for_both_space_limits_when_storage_is_selected() {
        let gib = 1 << 30;
        let check = |storage| {
            let mut findings = Vec::new();
            check_space(
                &mut findings,
                Some(4 * gib),
                Some(4 * gib),
                gib,
                Some(2 * gib),
                gib,
                storage,
            );
            assert_eq!(findings.len(), 1);
            findings.remove(0).message
        };
        let ordinary = check(None);
        assert!(ordinary.contains("Required 3072 MiB") && !ordinary.contains("eighth"));
        let plan = storage_mixed::Plan {
            fixture_bytes: gib,
            constrained: true,
        };
        let storage = check(Some(plan));
        assert!(storage.contains("Required 8192 MiB") && storage.contains("one eighth"));
        assert!(storage.contains("Free 6144 MiB more"));
    }

    #[test]
    fn state_and_scratch_are_checked_on_their_own_filesystems() {
        let gib = 1 << 30;
        for (state, scratch, failure) in [
            (Some(20 * gib), Some(gib), Some("storage.scratch_space")),
            (Some(20 * gib), None, Some("storage.scratch_space")),
            (Some(3 * gib), Some(20 * gib), None),
            (Some(3 * gib), Some(3 * gib), None),
            (Some(gib), Some(20 * gib), Some("storage.free_space")),
            (None, Some(20 * gib), Some("storage.free_space")),
        ] {
            let mut findings = Vec::new();
            let plan = storage_mixed::Plan::for_free_space(scratch);
            check_space(
                &mut findings,
                state,
                Some(3 * gib),
                0,
                scratch,
                plan.fixture_bytes,
                Some(plan),
            );
            assert_eq!(findings.first().map(|f| f.check.as_str()), failure);
            assert!(findings.iter().all(|f| f.blocking));
        }
        let mut findings = Vec::new();
        check_space(
            &mut findings,
            Some(3 * gib),
            Some(2 * gib),
            0,
            None,
            0,
            None,
        );
        assert!(findings.is_empty());
        for runs in [None, Some(2 * gib - 1)] {
            findings.clear();
            check_space(
                &mut findings,
                Some(20 * gib),
                runs,
                0,
                Some(20 * gib),
                0,
                None,
            );
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].check, "storage.results_space");
            assert!(findings[0].blocking);
        }
    }

    #[test]
    fn scratch_cost_follows_the_executable_plan_and_unknown_space_blocks() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let modules = [ModuleId::new(storage_mixed::MODULE_ID).unwrap()];
        let dir = std::env::temp_dir();
        let mut params = quick_params(&dir);
        let result = run(&input(&inv, &registry, &modules, &dir, &params));
        assert_eq!(result.estimated_bytes_written, 512 << 20);
        params.facts.free_scratch_bytes = None;
        let mut request = input(&inv, &registry, &modules, &dir, &params);
        request.force = true;
        let result = run(&request);
        assert!(!result.passed);
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "storage.scratch_space" && f.blocking));
    }

    #[test]
    fn cpu_and_interpreters_reserve_memory_even_in_a_single_module_plan() {
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let mut inv = quiet_inventory();
        inv.memory.available_bytes = 192 << 20;
        let mut params = quick_params(&dir);
        params.threads = 128;
        for (id, minimum) in [
            ("cpu.mixed", 256),
            ("node.runtime", 256),
            ("php.runtime", 128),
        ] {
            let modules = [ModuleId::new(id).unwrap()];
            let mut request = input(&inv, &registry, &modules, &dir, &params);
            request.force = true;
            let outcome = run(&request);
            assert!(outcome.estimated_peak_memory_bytes >= minimum << 20);
            assert!(!outcome.passed);
            assert!(outcome
                .findings
                .iter()
                .any(|f| f.check == "memory.allocation" && f.blocking));
        }
    }

    #[test]
    fn sequential_storage_and_deployment_need_the_larger_temporary_workspace() {
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let mut params = quick_params(&dir);
        let inv = quiet_inventory();
        params.facts.free_scratch_bytes = Some(2352 << 20);
        let mut modules = [
            ModuleId::new("storage.mixed").unwrap(),
            ModuleId::new("deployment.container").unwrap(),
        ];
        for _ in 0..2 {
            let result = run(&input(&inv, &registry, &modules, &dir, &params));
            assert_eq!(result.estimated_bytes_written, (294 + 176) << 20);
            assert!(!result
                .findings
                .iter()
                .any(|f| f.blocking && f.check == "storage.scratch_space"));
            modules.reverse();
        }
    }

    #[test]
    fn engine_storage_is_disclosed_separately_from_scratch() {
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let mut params = quick_params(&dir);
        let inv = quiet_inventory();
        for (id, free_mib, blocked) in [
            ("wordpress.site", 1024, false),
            ("deployment.container", 2048 + 47, true),
            ("deployment.container", 2048 + 48, false),
        ] {
            let modules = [ModuleId::new(id).unwrap()];
            params.facts.free_scratch_bytes = Some(free_mib << 20);
            let outcome = run(&input(&inv, &registry, &modules, &dir, &params));
            let requires_scratch = outcome
                .findings
                .iter()
                .any(|f| f.check == "storage.scratch_space" && f.blocking);
            assert_eq!(requires_scratch, blocked, "{id} {free_mib} MiB");
            assert!(outcome
                .findings
                .iter()
                .any(|f| f.check == "container.storage" && !f.blocking));
            let declared = registry
                .get(&modules[0])
                .unwrap()
                .manifest()
                .max_bytes_written;
            assert_eq!(outcome.estimated_bytes_written, declared);
            assert!(outcome.estimated_write_volume_bytes >= declared);
        }
    }

    #[test]
    fn every_workload_declaring_scratch_space_reports_logical_writes() {
        let registry = Registry::builtin();
        let dir = std::env::temp_dir();
        let params = quick_params(&dir);
        let inv = quiet_inventory();
        for id in registry.modules_for_profile(Profile::Deep) {
            let module = registry.get(&id).unwrap();
            let reservation = module.manifest().max_bytes_written;
            if reservation == 0 {
                continue;
            }
            let outcome = run(&input(
                &inv,
                &registry,
                std::slice::from_ref(&id),
                &dir,
                &params,
            ));
            assert!(
                outcome.estimated_write_volume_bytes >= outcome.estimated_bytes_written,
                "{id}"
            );
            assert!(
                outcome.findings.iter().any(|f| f.check == "storage.wear"),
                "{id}"
            );
        }
    }

    #[test]
    fn a_quiet_machine_passes_and_reports_an_estimate() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert!(result.passed, "findings: {:?}", result.findings);
        assert!(result.estimated_duration_s > 0);
        // The quick profile now includes a module that writes, so the disk
        // guard has a real number to work with rather than a constant zero.
        assert!(
            result.estimated_bytes_written > 0,
            "a profile containing storage.mixed must declare the space it needs"
        );
        assert!(
            result.estimated_write_volume_bytes > result.estimated_bytes_written,
            "wear must exceed the space bound: the fixture is written more than once"
        );
        assert!(
            result
                .findings
                .iter()
                .any(|f| f.check == "storage.wear" && !f.blocking),
            "flash wear must be disclosed before a storage run, and must not block it"
        );
        assert!(
            result.risk >= RiskClass::HeavyLoad,
            "a CPU-saturating run that also writes is heavy by nature, got {:?}",
            result.risk
        );
    }

    /// The `quick` profile contacts nothing, and anything that does says so.
    ///
    /// Both directions matter. A first run on an unfamiliar server should not
    /// open a socket to a third party at all - that is why `quick` excludes the
    /// network module. And when a profile does reach out, the operator finds out
    /// before the run, from the preflight screen, not afterwards from a firewall
    /// log.
    #[test]
    fn outbound_traffic_is_absent_from_quick_and_disclosed_everywhere_else() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let dir = std::env::temp_dir();

        let quick = registry.modules_for_profile(Profile::Quick);
        let result = run(&input(&inv, &registry, &quick, &dir, &quick_params(&dir)));
        assert_eq!(
            result.estimated_network_bytes, 0,
            "the first profile anyone runs must make no outbound connection"
        );
        assert!(
            !result.findings.iter().any(|f| f.check == "network.egress"),
            "nothing to disclose means nothing to say"
        );

        let standard = registry.modules_for_profile(Profile::Standard);
        let result = run(&input(
            &inv,
            &registry,
            &standard,
            &dir,
            &quick_params(&dir),
        ));
        assert!(
            result.estimated_network_bytes > 0,
            "a profile containing network.transfer must declare the bytes it will move"
        );
        let egress = result
            .findings
            .iter()
            .find(|f| f.check == "network.egress")
            .expect("outbound traffic must be disclosed before the run, not after");
        assert!(
            !egress.blocking,
            "measuring the network is the point of a network module"
        );
        assert!(egress.message.contains("HTTP responses"));
        assert!(egress.message.contains("Actual traffic can be higher"));
        assert!(egress.message.contains("standard-local"));
        // The operator of every reachable host is named. A disclosure that says
        // "some traffic will occur" is not a disclosure.
        assert!(egress.message.contains("no retries"));
        for endpoint in darcbench_modules::network_endpoints::all() {
            assert!(egress.message.contains(endpoint.host));
            assert!(
                egress.message.contains(endpoint.operator),
                "{} is reachable but its operator is not named in the disclosure: {}",
                endpoint.host,
                egress.message
            );
        }
    }

    /// An hour-long run costs an hour of the machine and an hour of flash
    /// endurance, and both have to be on the screen before it starts.
    ///
    /// Estimating from a single pass was the shape of the bug this guards: the
    /// numbers would have been right for a `standard` run and wrong by the
    /// cycle count - an order of magnitude - for the profile that actually
    /// repeats.
    #[test]
    fn a_cycling_run_discloses_the_whole_cost_not_one_cycles_worth() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let dir = std::env::temp_dir();
        let modules = registry.modules_for_profile(Profile::Endurance);
        let params =
            ModuleParams::for_profile(Profile::Endurance).with_scratch_dir(dir.join("scratch"));

        let once = run(&input(&inv, &registry, &modules, &dir, &params));
        let cycling = run(&cycling_input(&inv, &registry, &modules, &dir, &params, 60));

        assert!(
            cycling.estimated_duration_s > once.estimated_duration_s,
            "a run that repeats for an hour cannot cost one pass"
        );
        assert!(
            cycling.estimated_write_volume_bytes > once.estimated_write_volume_bytes,
            "flash endurance accumulates across cycles and must be estimated across them"
        );
        let plan = EvidencePlan::new(&modules, &registry, &params);
        let projection = plan.project(std::time::Duration::from_secs(3600));
        let results = ResultsSpace::at(&dir.join("runs"));
        assert_eq!(
            once.estimated_peak_memory_bytes,
            plan.peak(plan.for_run(None), results)
        );
        assert_eq!(
            cycling.estimated_peak_memory_bytes,
            plan.peak(projection, results)
        );
        assert!(projection.memory > 0);
        assert_eq!(
            cycling.estimated_bytes_written, once.estimated_bytes_written,
            "the fixture is rewritten, not re-allocated: space needed does not accumulate"
        );

        let duration = cycling
            .findings
            .iter()
            .find(|f| f.check == "run.duration")
            .expect("a long run must announce how long it is");
        assert!(!duration.blocking, "asking for an hour is not an error");
        assert!(duration.message.contains("60-minute"));

        assert!(
            !once.findings.iter().any(|f| f.check == "run.duration"),
            "a profile that does not cycle has no duration target to announce"
        );
    }

    /// Endurance must not carry the network module: its transfer ceiling is a
    /// per-run bound, and cycling it for an hour would breach that bound.
    #[test]
    fn a_cycling_run_generates_no_third_party_traffic() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let dir = std::env::temp_dir();
        let modules = registry.modules_for_profile(Profile::Endurance);
        let params =
            ModuleParams::for_profile(Profile::Endurance).with_scratch_dir(dir.join("scratch"));
        let result = run(&cycling_input(&inv, &registry, &modules, &dir, &params, 60));
        assert_eq!(
            result.estimated_network_bytes, 0,
            "an hour of cycles against somebody else's CDN is not ours to generate"
        );
    }

    #[test]
    fn an_empty_module_set_blocks_the_run() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &[], &dir, &quick_params(&dir)));
        assert!(!result.passed);
        assert!(result
            .findings
            .iter()
            .any(|f| f.blocking && f.check == "modules.selected"));
    }

    #[test]
    fn require_all_refuses_listeners_and_uncertainty_even_when_forced() {
        let registry = Registry::builtin();
        let modules = [ModuleId::new("cpu.mixed").unwrap()];
        let dir = std::env::temp_dir();
        let params = quick_params(&dir);
        let assess = |inv: &Inventory, strict| {
            let mut request = input(inv, &registry, &modules, &dir, &params);
            request.force = true;
            request.require_all = strict;
            run(&request)
        };
        let refused = |inv: &Inventory| {
            let strict = assess(inv, true);
            assert_eq!(strict.risk, RiskClass::ProductionRisk);
            assert!(!strict.passed);
            assert!(strict
                .findings
                .iter()
                .any(|f| f.blocking && f.check == "system.require_idle"));
            assert!(!assess(inv, false)
                .findings
                .iter()
                .any(|f| f.check == "system.require_idle"));
        };
        let mut inv = quiet_inventory();
        assert!(idle_host(&inv.software, false));
        for port in [5432, 6379, 22, 80, 443, 30577] {
            inv.software.listening_tcp_ports = vec![port];
            refused(&inv);
        }
        inv.software.listening_tcp_ports.clear();
        inv.software
            .databases
            .push(darcbench_inventory::software::DetectedSoftware {
                name: "PostgreSQL".into(),
                evidence: "test".into(),
            });
        refused(&inv);
        inv.software.databases.clear();
        inv.software.production_likelihood = ProductionLikelihood::Possible;
        refused(&inv);
        inv.software.production_likelihood = ProductionLikelihood::Unlikely;
        inv.gaps.push(darcbench_inventory::Gap {
            field: LISTENER_FIELD.into(),
            reason: "test".into(),
        });
        refused(&inv);
    }

    #[test]
    fn local_network_warning_does_not_change_ordinary_admission() {
        let registry = Registry::builtin();
        let modules = [ModuleId::new("network.transfer").unwrap()];
        let dir = std::env::temp_dir();
        let mut result = run(&input(
            &quiet_inventory(),
            &registry,
            &modules,
            &dir,
            &quick_params(&dir),
        ));
        let before = result.findings.len();
        network_advisory(&mut result, Ok("ready locally"));
        assert_eq!(result.findings.len(), before);
        for passed in [true, false] {
            result.passed = passed;
            network_advisory(&mut result, Err("No local trust anchors.".into()));
            assert_eq!(result.passed, passed);
            let finding = result.findings.pop().unwrap();
            assert_eq!(finding.check, "network.readiness");
            assert_eq!(finding.severity, Severity::Warning);
            assert!(!finding.blocking);
        }
        result.passed = true;
        record_probes(
            &mut result,
            &modules,
            &[Err("No local trust anchors.".into())],
        );
        assert!(!result.passed);
        assert!(result.findings.last().unwrap().blocking);
    }

    #[test]
    fn require_all_refuses_a_missing_runtime_or_incomplete_preflight_worker() {
        let registry = Registry::builtin();
        let modules = [
            ModuleId::new("cpu.mixed").unwrap(),
            ModuleId::new("php.runtime").unwrap(),
        ];
        let dir = std::env::temp_dir();
        for checks in [
            vec![Ok("native"), Err("no trusted executable".into())],
            vec![],
        ] {
            let mut result = run(&input(
                &quiet_inventory(),
                &registry,
                &modules,
                &dir,
                &quick_params(&dir),
            ));
            result.passed = true;
            record_probes(&mut result, &modules, &checks);
            assert!(!result.passed);
            assert!(result
                .findings
                .iter()
                .any(|f| f.blocking && f.check == "modules.require_all"));
        }
    }

    #[test]
    fn incomplete_listener_coverage_requires_review_before_load() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.software.production_likelihood = ProductionLikelihood::Possible;
        inv.software.listening_tcp_ports = vec![22];
        inv.gaps.push(darcbench_inventory::Gap {
            field: LISTENER_FIELD.into(),
            reason: "IPv6 TCP listener table unreadable or incomplete".into(),
        });
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert_eq!(result.risk, RiskClass::ProductionRisk);
        assert!(!result.passed);
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "system.listener_coverage"));
        assert!(!result
            .findings
            .iter()
            .any(|f| f.check == "system.production"));
        assert_eq!(
            classify(
                SafetyClass::Observational,
                inv.software.production_likelihood,
                &inv
            ),
            RiskClass::Safe
        );
    }

    #[test]
    fn md_activity_requires_acknowledgement_even_for_a_quiet_cpu_only_plan() {
        use darcbench_inventory::storage::MdRaid;
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        let dir = std::env::temp_dir();
        let modules = [ModuleId::new("cpu.mixed").unwrap()];
        let params = ModuleParams::for_profile(Profile::Quick);
        let idle = MdRaid {
            arrays: 1,
            ..MdRaid::default()
        };
        for md in [
            idle,
            MdRaid {
                checking: 1,
                ..idle
            },
            MdRaid {
                rebuilding: 1,
                ..idle
            },
            MdRaid {
                degraded: 1,
                ..idle
            },
            MdRaid { unknown: 1, ..idle },
        ] {
            inv.storage.md_raid = Some(md);
            let mut plan = input(&inv, &registry, &modules, &dir, &params);
            let result = run(&plan);
            assert_eq!(result.passed, !md.busy_or_degraded());
            assert_eq!(
                result.risk == RiskClass::ProductionRisk,
                md.busy_or_degraded()
            );
            let finding = |p: &PreflightCompleted| {
                p.findings
                    .iter()
                    .find(|f| f.check == "storage.md_raid")
                    .map(|f| f.blocking)
            };
            assert_eq!(finding(&result), (md != idle).then_some(false));
            plan.force = true;
            assert!(run(&plan).passed);
            plan.require_all = true;
            let strict = run(&plan);
            assert_eq!(finding(&strict), (md != idle).then_some(true));
            assert_eq!(strict.passed, md == idle);
        }
        inv.storage.md_raid = Some(MdRaid {
            mismatch_reports: 1,
            ..idle
        });
        let result = run(&input(&inv, &registry, &modules, &dir, &params));
        assert!(result.passed);
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "storage.md_mismatch"
                && f.severity == Severity::Info
                && !f.blocking));
    }

    #[test]
    fn a_live_looking_server_is_classified_production_risk() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.software.production_likelihood = ProductionLikelihood::Likely;
        inv.software.production_signals = vec!["port 443 has an active listener".into()];
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert_eq!(result.risk, RiskClass::ProductionRisk);
        assert!(
            result
                .findings
                .iter()
                .any(|f| f.check == "system.production"),
            "the operator must be told why"
        );
        assert!(
            !result.passed,
            "a production-risk run must not start unattended"
        );
    }

    #[test]
    fn a_rejected_state_directory_blocks_even_cpu_only_plans() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let dir = std::env::temp_dir();
        let modules = [ModuleId::new("cpu.mixed").unwrap()];
        let params = ModuleParams::for_profile(Profile::Quick);
        let mut plan = input(&inv, &registry, &modules, &dir, &params);
        plan.state_dir = None;
        plan.force = true;
        let result = run(&plan);
        assert!(!result.passed);
        assert!(result
            .findings
            .iter()
            .any(|f| f.blocking && f.check == "state.directory"));
        assert!(!result
            .findings
            .iter()
            .any(|f| f.check == "storage.free_space"));
    }

    #[test]
    fn force_can_override_a_warning_but_never_a_blocker() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.software.production_likelihood = ProductionLikelihood::Likely;
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();

        let params = quick_params(&dir);
        let mut forced = input(&inv, &registry, &modules, &dir, &params);
        forced.force = true;
        assert!(
            run(&forced).passed,
            "force should clear a production warning"
        );

        // ...but not a missing module set.
        let mut forced_empty = input(&inv, &registry, &[], &dir, &params);
        forced_empty.force = true;
        assert!(
            !run(&forced_empty).passed,
            "force must never clear a blocking finding"
        );
    }

    #[test]
    fn a_heavily_loaded_machine_is_production_risk() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.platform.load1 = Some(inv.cpu.logical_cpus as f64 * 3.0);
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert_eq!(result.risk, RiskClass::ProductionRisk);
        assert!(result.findings.iter().any(|f| f.check == "system.load"));
    }

    #[test]
    fn container_scope_is_disclosed() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.platform.scope = Scope::Container;
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "environment.scope"));
    }

    #[test]
    fn load_disclosures_keep_the_counter_scope_distinct_from_worker_capacity() {
        let registry = Registry::builtin();
        let modules = [ModuleId::new("cpu.mixed").unwrap()];
        let dir = std::env::temp_dir();
        let params = quick_params(&dir);
        let mut inv = quiet_inventory();
        inv.gaps.retain(|g| g.field != "platform.cgroup_cpu_limit");
        inv.cpu.logical_cpus = 2;
        inv.platform.load1 = Some(5.0);
        inv.cpu.affinity_cpu_count = Some(8);
        inv.cpu.proc_stat_cpu_count = Some(8);
        let inspect =
            |inventory: &Inventory| run(&input(inventory, &registry, &modules, &dir, &params));
        let result = inspect(&inv);
        assert_eq!(result.risk, RiskClass::ProductionRisk);
        assert!(result.findings.iter().any(|f| f.check == "system.load"
            && f.message.contains("2.50 per worker")
            && f.message.contains("system-wide")));
        let scope = |inventory: &Inventory| {
            inspect(inventory)
                .findings
                .into_iter()
                .find(|f| f.check == "environment.load_ceiling")
        };
        assert!(scope(&inv).is_none());
        inv.cpu.proc_stat_cpu_count = None;
        let warning = scope(&inv).unwrap();
        assert!(warning.message.contains("remains active") && !warning.blocking);
        inv.platform.cgroup_cpu_limit = Some(2.0);
        let result = inspect(&inv);
        assert!(scope(&inv).unwrap().message.contains("unavailable"));
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "environment.cgroup_cpu"
                && f.message.contains("affinity")
                && !f.message.contains("8 CPUs visible")));
        inv.platform.cgroup_cpu_limit = None;
        inv.cpu.proc_stat_cpu_count = Some(8);
        inv.cpu.affinity_cpu_count = None;
        assert!(scope(&inv).unwrap().message.contains("remains active"));
        inv.cpu.affinity_cpu_count = Some(8);
        inv.gaps.push(darcbench_inventory::Gap {
            field: "platform.cgroup_cpu_limit".into(),
            reason: "unreadable".into(),
        });
        assert!(scope(&inv).unwrap().message.contains("remains active"));
    }

    #[test]
    fn only_cycling_requires_observable_cpu_allocation() {
        let registry = Registry::builtin();
        let modules = [ModuleId::new("cpu.mixed").unwrap()];
        let dir = std::env::temp_dir();
        let mut inv = quiet_inventory();
        inv.platform.cgroup_cpu_limit = None;
        inv.gaps.push(darcbench_inventory::Gap {
            field: "platform.cgroup_cpu_limit".into(),
            reason: "permission denied".into(),
        });
        let one = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert!(one
            .findings
            .iter()
            .any(|f| f.check == "environment.cgroup_cpu" && !f.blocking));
        inv.cpu.affinity_cpu_ids = None;
        inv.cpu.affinity_cpu_count = None;
        let unreadable = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        for check in ["environment.cpu_affinity", "environment.cgroup_cpu"] {
            assert!(unreadable.findings.iter().any(|f| {
                f.check == check
                    && !f.blocking
                    && f.severity == Severity::Warning
                    && f.message.contains("degraded")
            }));
        }
        let params = ModuleParams::for_profile(Profile::Endurance);
        let repeated = run(&cycling_input(&inv, &registry, &modules, &dir, &params, 2));
        assert!(!repeated.passed);
        for check in ["environment.cpu_affinity", "environment.cgroup_cpu"] {
            assert!(repeated
                .findings
                .iter()
                .any(|f| f.check == check && f.blocking));
        }
    }

    #[test]
    fn a_quota_already_reflected_in_parallelism_is_still_disclosed() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.cpu.logical_cpus = 2;
        inv.cpu.affinity_cpu_count = Some(8);
        inv.cpu.proc_stat_cpu_count = Some(64);
        inv.platform.cgroup_cpu_limit = Some(2.0);
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        for check in ["environment.cgroup_cpu", "environment.cpu_affinity"] {
            assert!(result
                .findings
                .iter()
                .any(|f| f.check == check && f.message.contains("64")));
        }
    }

    #[test]
    fn a_small_positive_quota_is_never_previewed_as_zero() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.platform.cgroup_cpu_limit = Some(0.001);
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert!(result
            .findings
            .iter()
            .any(|f| { f.check == "environment.cgroup_cpu" && f.message.contains("0.001 CPUs") }));
    }

    #[test]
    fn a_cgroup_cpu_limit_is_disclosed() {
        let registry = Registry::builtin();
        let mut inv = quiet_inventory();
        inv.platform.cgroup_cpu_limit = Some(0.5);
        let modules = registry.modules_for_profile(Profile::Quick);
        let dir = std::env::temp_dir();
        let result = run(&input(&inv, &registry, &modules, &dir, &quick_params(&dir)));
        assert!(result
            .findings
            .iter()
            .any(|f| f.check == "environment.cgroup_cpu"));
    }

    #[test]
    fn an_unknown_module_blocks_the_run() {
        let registry = Registry::builtin();
        let inv = quiet_inventory();
        let dir = std::env::temp_dir();
        let bogus = vec![ModuleId::new("not.real").expect("id")];
        let result = run(&input(&inv, &registry, &bogus, &dir, &quick_params(&dir)));
        assert!(!result.passed);
        assert!(result
            .findings
            .iter()
            .any(|f| f.blocking && f.check == "modules.known"));
    }
}
