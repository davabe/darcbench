//! Check the measurements before accepting a score derived from them.

use std::collections::BTreeSet;

mod cache;
mod calibration;
pub(crate) use calibration::calibration_floor_ms;
use calibration::{confirmed_batch, confirmed_kernel};
mod interrupted;
pub use interrupted::{
    interrupted_attempts, InterruptedAttempt, InterruptedDetail, PgbenchPhase, PgbenchStop,
};
pub(crate) use io_validation::storage::storage_calibration;
pub(crate) use io_validation::web::unresolved_web_latencies;
pub use io_validation::web::{
    capacity_diagnostics, latency_diagnostics, WebCapacity, WebCapacityShape, WebLatency, WebTail,
    WebWindow,
};
mod deployment;
mod kernel_stream;
mod memory;
pub(crate) use memory::check_reservation;
mod network;
pub use network::paths::{measured_network_paths, NetworkPath};
mod oltp;
pub use oltp::{pgbench_timing_diagnostics, PgbenchP95, PgbenchTiming};
mod sandbox;
mod scaling;
pub(crate) use scaling::scaling;
pub use scaling::{cpu_scaling_diagnostics, CpuScaling, KernelScaling};
pub(crate) mod stream;
mod summary;
mod wordpress;
mod workers;

use darcbench_protocol::{
    metrics::ModuleStatus, stats::summary_matches_samples, Metric, ModuleResult, Profile,
};
use darcbench_scoring::ScoringModel;

/// Participation in the measured summary is independent of outlier flags.
/// In particular, some producers retain a zero for an unsuccessful attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RepetitionRole {
    Warmup,
    Unsuccessful,
    Measured,
}

fn uses_failure_markers(id: &str) -> bool {
    matches!(
        id,
        "network.transfer" | "web.static" | "php.runtime" | "node.runtime"
    )
}

impl RepetitionRole {
    pub fn of(id: &str, sample: &darcbench_protocol::MetricSample) -> Self {
        if sample.warmup {
            Self::Warmup
        } else if sample.value <= 0.0 && uses_failure_markers(id) {
            Self::Unsuccessful
        } else {
            Self::Measured
        }
    }
}

/// Only sampled metrics were independently reconstructed from repetitions.
/// These public counters also form the common JSON projection used by
/// offline verification and private rescoring jobs. Keep them aggregate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct EvidenceCounts {
    pub sampled_metrics: usize,
    pub summary_only_metrics: usize,
    /// Completed or degraded module results with a known metric contract.
    /// Each cycle contributes a separate result.
    pub contract_checked_modules: usize,
    /// Completed or degraded results checked only for general consistency,
    /// including historical versions without a complete metric contract.
    pub unknown_contract_modules: usize,
    /// Completed or degraded results without a fully bound comparison record.
    pub missing_comparability_records: usize,
    /// Distinct modules whose bound workload facts differ across cycles.
    pub changed_comparability_modules: usize,
    /// Distinct CPU allocation reads explicitly marked unavailable.
    /// Older inventories may lack evidence of a read in either direction.
    pub cpu_allocation_gaps: usize,
    /// Other distinct inventory gaps relevant to the measured modules.
    pub system_inventory_gaps: usize,
    /// Storage results without a verified binding to a visible block extent.
    pub unresolved_storage_targets: usize,
    /// Distinct QD1 p99 series below the 100 operation floor in any pass.
    pub undersampled_storage_tails: usize,
    /// Distinct QD1 p99 series with a measured rank below timer resolution.
    pub unresolved_storage_tails: usize,
    /// Distinct Valkey PING metric keys reported as zero.
    pub unresolved_cache_latencies: usize,
    /// Network metrics with no stable measured endpoint and IP family set.
    pub unresolved_network_paths: usize,
    /// Measured Web capacity windows with neither a success nor an error.
    pub empty_web_capacity_windows: usize,
    /// Distinct Web latency metrics with zero timings despite successful requests.
    pub unresolved_web_latencies: usize,
    /// Failed or cancelled attempts, irrespective of workload version.
    pub incomplete_modules: usize,
    /// Explicitly skipped modules and unstarted slots in an interrupted pass.
    pub unattempted_modules: usize,
}

impl EvidenceCounts {
    /// Only full coverage can support a server validation claim.
    pub fn all_contracts_checked(&self) -> bool {
        self.contract_checked_modules > 0
            && self.unknown_contract_modules == 0
            && self.incomplete_modules == 0
            && self.unattempted_modules == 0
    }

    pub fn comparison_facts_checked(&self) -> bool {
        self.all_contracts_checked()
            && self.missing_comparability_records == 0
            && self.changed_comparability_modules == 0
            && self.cpu_allocation_gaps == 0
            && self.system_inventory_gaps == 0
            && self.unresolved_storage_targets == 0
            && self.undersampled_storage_tails == 0
            && self.unresolved_storage_tails == 0
            && self.unresolved_cache_latencies == 0
            && self.unresolved_network_paths == 0
            && self.empty_web_capacity_windows == 0
            && self.unresolved_web_latencies == 0
    }
}

/// A location in the original bundle, without copying any untrusted label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub struct InconsistentMetric {
    pub module_index: usize,
    pub metric_index: usize,
    pub field: &'static str,
}

impl InconsistentMetric {
    /// Run-wide checks have no module or metric location. Their numeric
    /// indices are placeholders and must never be shown as coordinates.
    pub fn is_global(&self) -> bool {
        self.field.starts_with("run.")
            || self.field.starts_with("environment.")
            || self.field == "telemetry"
    }
}

impl std::fmt::Display for InconsistentMetric {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_global() {
            return f.write_str(self.field);
        }
        write!(f, "modules[{}]", self.module_index)?;
        if !self.field.starts_with("context.")
            && !self.field.starts_with("module.")
            && !matches!(self.field, "metrics" | "duration_ms" | "cycle")
        {
            write!(f, ".metrics[{}]", self.metric_index)?;
        }
        write!(f, ".{}", self.field)
    }
}

pub(crate) fn check_bundle(
    bundle: &crate::Bundle,
    model: Option<&ScoringModel>,
) -> Result<EvidenceCounts, InconsistentMetric> {
    check_plan(bundle)?;
    if bundle.run.workload_profile.is_some()
        && bundle.run.environment_digest != bundle.environment.performance_digest()
    {
        return Err(InconsistentMetric {
            module_index: 0,
            metric_index: 0,
            field: "run.environment_digest",
        });
    }
    if !bundle.telemetry_consistent() {
        return Err(InconsistentMetric {
            module_index: 0,
            metric_index: 0,
            field: "telemetry",
        });
    }
    let mut counts = check(
        &bundle.modules,
        model,
        bundle.run.profile,
        bundle.run.workload_profile,
        Some(&bundle.environment),
    )?;
    check_reservation(bundle, None)?;
    workers::check(bundle)?;
    let coverage = comparison_coverage(bundle)?;
    counts.missing_comparability_records = coverage.missing_records;
    counts.changed_comparability_modules = coverage.changed.len();
    counts.cpu_allocation_gaps = coverage.cpu_allocation_gaps;
    counts.system_inventory_gaps = coverage.system_inventory_gaps;
    counts.unresolved_storage_targets = coverage.unresolved_storage_targets;
    counts.undersampled_storage_tails = coverage.undersampled_tails.len();
    counts.unresolved_storage_tails = coverage.unresolved_tails.len();
    counts.unresolved_cache_latencies = coverage.unresolved_cache.len();
    counts.unresolved_network_paths = coverage.unresolved_network.len();
    counts.empty_web_capacity_windows = coverage.idle_web.values().sum();
    counts.unresolved_web_latencies = coverage.unresolved_web.len();
    let width = bundle.run.modules.len();
    if width != 0 {
        // A cancellation can arrive before the first module or immediately
        // after opening another telemetry window. Count only evidenced passes.
        let cycles = bundle
            .modules
            .len()
            .div_ceil(width)
            .max(1)
            .max(bundle.telemetry.cycle_windows.len());
        counts.unattempted_modules += cycles.saturating_mul(width) - bundle.modules.len();
    }
    Ok(counts)
}

#[derive(Debug, Default)]
pub(crate) struct ComparisonCoverage<'a> {
    pub missing_records: usize,
    pub cpu_allocation_gaps: usize,
    pub system_inventory_gaps: usize,
    pub unresolved_storage_targets: usize,
    pub incomplete: BTreeSet<&'a str>,
    pub changed: BTreeSet<&'a str>,
    pub undersampled_tails: BTreeSet<&'static str>,
    pub unresolved_tails: BTreeSet<&'static str>,
    pub unresolved_cache: BTreeSet<&'static str>,
    pub unresolved_network: BTreeSet<&'static str>,
    pub idle_web: std::collections::BTreeMap<&'a str, usize>,
    pub unresolved_web: BTreeSet<&'static str>,
}

pub(crate) const STORAGE_TAIL_KEYS: [(&str, &str); 2] = [
    ("random_read_4k.qd1", "latency_read_4k.p99"),
    ("random_write_4k.qd1", "latency_write_4k.p99"),
];

/// The signed primary shape remains available even if its derived
/// latency metric was withheld in every cycle.
pub(crate) fn storage_tail_rows(
    module: &ModuleResult,
) -> impl Iterator<Item = (&'static str, &serde_json::Value)> {
    let counts = match (module.module.id.as_str(), module.module.version.as_str()) {
        ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0") => {
            module.context.get("io_counts")
        }
        _ => None,
    };
    STORAGE_TAIL_KEYS
        .into_iter()
        .filter_map(move |(shape, key)| Some((key, counts?.get(shape)?)))
}

/// A zero duration supplies no positive denominator for a latency ratio.
pub(crate) fn unresolved_storage_tails(
    module: &ModuleResult,
) -> impl Iterator<Item = &'static str> + '_ {
    storage_tail_rows(module).filter_map(|(key, row)| {
        let zero = row
            .get("tail_observations")?
            .as_array()?
            .iter()
            .any(|p| p.get("p99_ms").and_then(serde_json::Value::as_f64) == Some(0.0));
        zero.then_some(key)
    })
}

pub(crate) fn unresolved_cache_latencies(
    module: &ModuleResult,
) -> impl Iterator<Item = &'static str> + '_ {
    ["roundtrip.unloaded_mean", "roundtrip.unloaded_max"]
        .into_iter()
        .filter(|key| {
            module.module.id.as_str() == "database.cache"
                && module.metric(key).is_some_and(|metric| metric.value == 0.0)
        })
}

/// Version 2.0.0 could finish a measured window before dispatching any
/// request. Its positive-only summary cannot distinguish this from steady
/// service. Reconstruct each gap without editing the signed score.
pub(crate) fn idle_web_windows(module: &ModuleResult) -> impl Iterator<Item = &str> {
    module
        .context
        .get("capacity_attempts")
        .filter(|_| io_validation::web::supported(module))
        .and_then(|a| a.as_object())
        .into_iter()
        .flatten()
        .flat_map(|(key, attempts)| {
            attempts
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| {
                    a["warmup"].as_bool() == Some(false)
                        && a["completed"].as_u64() == Some(0)
                        && a["errors"].as_u64() == Some(0)
                })
                .map(move |_| key.as_str())
        })
}

/// Derive a local comparison key after verifying the original fingerprint
/// against this bundle. CPU 1.1.1 through 1.2.0 recorded runtime feature
/// checks separately. Include those signed facts when available, so a change
/// between cycles or runs cannot disappear behind a matching architecture.
/// This derived key is never written back to the signed bundle.
pub fn effective_comparability_record(
    module: &ModuleResult,
    meta: &crate::BundleMeta,
    environment: &serde_json::Value,
) -> Result<Option<crate::bundle::ComparabilityRecord>, crate::bundle::ComparabilityRecordError> {
    let Some(record) = crate::bundle::bound_comparability_record(module, meta, environment)? else {
        return Ok(None);
    };
    if module.module.id.as_str() != "cpu.mixed"
        || !matches!(module.module.version.as_str(), "1.1.1" | "1.1.2" | "1.2.0")
    {
        return Ok(Some(record));
    }
    let Some(arch) = record
        .facts
        .get("platform.architecture")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(None);
    };
    if !workers::complete_dispatch(module, arch) {
        return Ok(None);
    }
    let mut keys: Vec<_> = record.facts.into_keys().collect();
    keys.push("isa_dispatch".into());
    crate::bundle::build_comparability_record(module, meta, environment, &keys).map(Some)
}

/// Split the optional backing extent from the observed mount policy.
/// An absent extent is a coverage gap. It cannot contradict a known disk.
pub fn comparison_fields(
    mut facts: std::collections::BTreeMap<String, serde_json::Value>,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    if let Some(serde_json::Value::Object(mount)) = facts.get_mut("scratch_mount") {
        if let Some(device) = mount.remove("device").filter(|v| !v.is_null()) {
            facts.insert("scratch_mount.device".into(), device);
        }
    }
    facts
}

/// A changing configuration can faithfully describe a signed run. Keep its
/// historical arithmetic reproducible and withhold comparison eligibility.
pub(crate) fn comparison_coverage(
    bundle: &crate::Bundle,
) -> Result<ComparisonCoverage<'_>, InconsistentMetric> {
    let environment = bundle.comparison_environment();
    // Allocation is shared by the whole plan. Count explicit inventory
    // gaps once. A missing historical field alone says nothing about a
    // failed read, and a valid workload fingerprint cannot resolve one.
    let missing = |field: &str| bundle.environment.gaps.iter().any(|g| g.field == field);
    let count = |fields: &[&str]| fields.iter().filter(|field| missing(field)).count();
    let cpu_allocation_gaps = count(&[
        "platform.cgroup_cpu_limit",
        "cpu.affinity_cpu_ids",
        "cpu.logical_cpus",
    ]);
    let shared = count(&[
        "platform.kernel_release",
        "cpu.proc_stat_cpu_count",
        "memory",
        "memory.available_bytes",
    ]) + usize::from(
        bundle.environment.platform.cgroup_mem_unresolved
            || missing("platform.cgroup_mem_available_bytes"),
    );
    // A diskless guest can still measure CPU. Limit subsystem-specific
    // uncertainty to plans that actually obtained metrics for that subsystem.
    let mut scoped = std::collections::BTreeSet::new();
    let missing_disk = missing("storage.devices");
    let missing_nic = missing("network.interfaces");
    let mut coverage = ComparisonCoverage {
        cpu_allocation_gaps,
        system_inventory_gaps: shared,
        ..Default::default()
    };
    let mut observed = std::collections::BTreeMap::new();
    for (module_index, module) in bundle.modules.iter().enumerate() {
        if !matches!(
            module.status,
            ModuleStatus::Completed | ModuleStatus::Degraded
        ) {
            continue;
        }
        let id = module.module.id.as_str();
        let affected =
            (missing_disk && id == "storage.mixed") || (missing_nic && id == "network.transfer");
        if affected && scoped.insert(id) {
            coverage.system_inventory_gaps += 1;
        }
        if cpu_allocation_gaps != 0 || shared != 0 || affected {
            coverage.incomplete.insert(id);
        }
        if id == "storage.mixed" {
            for (key, row) in storage_tail_rows(module) {
                if row
                    .get("operations_per_repetition")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|n| n < 100)
                {
                    coverage.undersampled_tails.insert(key);
                }
            }
            let invalid = || InconsistentMetric {
                module_index,
                metric_index: 0,
                field: "context.scratch_mount",
            };
            let target = io_validation::storage::scratch_mount(module).map_err(|_| invalid())?;
            if let Some(mount) = target.filter(|m| m.has_device()) {
                let disks = bundle
                    .environment
                    .storage
                    .devices
                    .iter()
                    .map(|d| (d.name.as_str(), d.size_bytes));
                if !mount.matches_inventory(disks) {
                    return Err(invalid());
                }
            } else {
                coverage.unresolved_storage_targets += 1;
                coverage.incomplete.insert(id);
            }
        }
        for key in idle_web_windows(module) {
            *coverage.idle_web.entry(key).or_default() += 1;
        }
        coverage
            .unresolved_web
            .extend(unresolved_web_latencies(module));
        coverage
            .unresolved_tails
            .extend(unresolved_storage_tails(module));
        coverage
            .unresolved_cache
            .extend(unresolved_cache_latencies(module));
        coverage.unresolved_network.extend(
            measured_network_paths(module)
                .into_iter()
                .filter_map(|(key, paths)| paths.is_none().then_some(key)),
        );
        let binding = if comparability_keys(id, &module.module.version).is_some() {
            effective_comparability_record(module, &bundle.meta, &environment)
        } else {
            Ok(None)
        };
        match binding {
            Ok(Some(record)) => {
                // Remember each field across gaps. A missing extent between
                // two different disks must never hide the observed change.
                for (key, value) in comparison_fields(record.facts) {
                    if observed.entry((id, key)).or_insert_with(|| value.clone()) != &value {
                        coverage.changed.insert(id);
                    }
                }
            }
            Ok(None) => {
                coverage.missing_records += 1;
                coverage.incomplete.insert(id);
            }
            Err(_) => {
                return Err(InconsistentMetric {
                    module_index,
                    metric_index: 0,
                    field: "context.darcbench.comparability",
                })
            }
        }
    }
    Ok(coverage)
}

/// Version gates shared by the signed summary, partial streams and replay.
/// A new runtime has to opt into the whole evidence contract in one place.
/// Memory reservation forecasts remain frozen separately for each plan.
#[derive(Clone, Copy)]
enum RuntimeContract {
    Legacy,
    Calibration,
    StartupWait,
    ResidentWatch(u64),
}

impl RuntimeContract {
    fn lookup(id: &str, version: &str) -> Option<Self> {
        Some(match (id, version) {
            ("php.runtime", "1.0.1" | "1.0.2") | ("node.runtime", "1.0.1") => Self::Legacy,
            ("php.runtime", "1.1.0") | ("node.runtime", "2.0.0") => Self::Calibration,
            ("php.runtime", "2.0.0" | "2.0.1") | ("node.runtime", "3.0.0" | "3.0.1" | "4.0.0") => {
                Self::StartupWait
            }
            ("php.runtime", "2.0.2") => Self::ResidentWatch(128 << 20),
            ("node.runtime", "4.0.1") => Self::ResidentWatch(256 << 20),
            _ => return None,
        })
    }

    fn calibrated(self) -> bool {
        !matches!(self, Self::Legacy)
    }

    fn startup_wait(self) -> bool {
        matches!(self, Self::StartupWait | Self::ResidentWatch(_))
    }
}

/// Immutable fact lists from the first signed workload-profile contract.
/// Cross-checked against the published manifests in the contract suite.
/// Older and unrecognised versions have no complete comparison contract.
pub(crate) fn comparability_keys(id: &str, version: &str) -> Option<&'static [&'static str]> {
    let keys: &[&str] = match (id, version) {
        ("cpu.mixed", "1.1.1" | "1.1.2" | "1.2.0" | "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0") => {
            const KEYS: &[&str] = &[
                "module.version",
                "platform.architecture",
                "agent.build_target",
                "threads",
                "calibration_policy",
                "isa_dispatch",
            ];
            match version {
                "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0" => KEYS,
                "1.2.0" => &KEYS[..5],
                _ => &KEYS[..4],
            }
        }
        ("database.cache", "2.0.0" | "2.1.0" | "2.2.0") => {
            const KEYS: &[&str] = &[
                "valkey_image",
                "valkey_version",
                "clients",
                "value_bytes",
                "keyspace",
                "preloaded_keys",
                "requests_per_command",
                "pipeline_depth",
                "appendonly",
                "save",
                "io_threads",
                "data_directory_is_tmpfs",
                "sandbox",
            ];
            if version == "2.0.0" {
                &KEYS[..12]
            } else {
                KEYS
            }
        }
        ("database.oltp", _) => oltp::comparability(version)?,
        ("deployment.container", "1.0.1" | "1.0.2" | "2.0.0" | "2.0.1" | "3.0.0" | "3.1.0") => {
            const KEYS: &[&str] = &[
                "runtime",
                "runtime_version",
                "storage_driver",
                "context_bytes",
                "layers",
                "sandbox",
            ];
            if matches!(version, "2.0.0" | "2.0.1" | "3.0.0" | "3.1.0") {
                KEYS
            } else {
                &KEYS[..5]
            }
        }
        ("memory.bandwidth", "3.0.0" | "3.0.1" | "3.1.0" | "3.1.1" | "3.1.2" | "4.0.0") => {
            const KEYS: &[&str] = &[
                "module.version",
                "platform.architecture",
                "agent.build_target",
                "threads",
                "plan.single_bytes",
                "plan.multi_bytes_per_thread",
                "plan.llc_bytes",
                "plan.cache_bytes",
                "plan.llc_assumed",
                "plan.l2_assumed",
                "plan.l2_bytes",
                "calibration_policy",
                "cache_domains",
            ];
            match version {
                "3.0.0" => &KEYS[..10],
                "3.0.1" => &KEYS[..11],
                "3.1.0" | "3.1.1" => &KEYS[..12],
                _ => KEYS,
            }
        }
        ("network.transfer", "3.0.0" | "4.0.0" | "4.0.1") => &[
            "module.version",
            "agent.build_target",
            "endpoints",
            "ipv6_available",
        ],
        ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0") => {
            const KEYS: &[&str] = &[
                "module.version",
                "agent.build_target",
                "filesystem",
                "plan.fixture_bytes",
                "plan.direct_io",
                "scratch_mount",
            ];
            if matches!(version, "3.1.2" | "3.1.3" | "4.0.0") {
                KEYS
            } else {
                &KEYS[..5]
            }
        }
        ("node.runtime", _) => {
            const KEYS: &[&str] = &[
                "module.version",
                "agent.build_target",
                "node.version",
                "node.v8",
                "node.jitless",
                "startup_wait_method",
            ];
            match RuntimeContract::lookup(id, version)? {
                RuntimeContract::Legacy => return None,
                RuntimeContract::Calibration => &KEYS[..5],
                RuntimeContract::StartupWait | RuntimeContract::ResidentWatch(_) => KEYS,
            }
        }
        ("php.runtime", _) => {
            const KEYS: &[&str] = &[
                "module.version",
                "agent.build_target",
                "php.version",
                "php.sapi",
                "php.opcache_enabled",
                "php.zts",
                "startup_wait_method",
            ];
            if RuntimeContract::lookup(id, version)?.startup_wait() {
                KEYS
            } else {
                &KEYS[..6]
            }
        }
        ("web.static", "2.0.0" | "2.0.1" | "2.1.0" | "2.1.1" | "2.1.2" | "2.2.0") => &[
            "module.version",
            "agent.build_target",
            "connections",
            "object_sizes",
            "protocol",
            "tls_resumption",
            "measured_reps",
            "latency_load_share",
        ],
        ("wordpress.site", "1.0.1" | "1.0.2" | "1.1.0" | "2.0.0" | "2.0.1") => {
            const KEYS: &[&str] = &[
                "wordpress_image",
                "wordpress_version",
                "php_version",
                "mariadb_image",
                "mariadb_version",
                "fixture_version",
                "fixture_checksum",
                "object_cache",
                "page_cache",
                "opcache",
                "theme",
                "sandbox",
                "capacity.workers",
            ];
            match version {
                "2.0.0" | "2.0.1" => KEYS,
                "1.1.0" => &KEYS[..12],
                _ => &KEYS[..11],
            }
        }
        _ => return None,
    };
    Some(keys)
}

fn requires_workload_profile(id: &str, version: &str) -> bool {
    comparability_keys(id, version).is_some()
        || matches!((id, version), ("database.cache" | "node.runtime", "1.0.1"))
}

/// The agent stops normally after n passes when elapsed + elapsed / n
/// exceeds the target. The true cycling time is strictly below this upper
/// bound because both the run clock and event timestamps truncate to ms.
/// Meeting this necessary condition cannot prove the full time was active.
pub(crate) fn could_finish_endurance(minutes: u32, cycles: usize, upper_ms: u64) -> bool {
    let n = cycles as u128;
    n >= 2 && (u128::from(upper_ms) + 1) * (n + 1) > u128::from(minutes) * 60_000 * n
}

/// Whether the run says that it completed because the writes it announced
/// were spent. This excuses the target above, so the event log has to agree:
/// `check_storage_budget` replays the allowance and finds no room for a pass.
pub(crate) fn completed_at_write_allowance(run: &crate::bundle::RunRecord) -> bool {
    run.state == darcbench_protocol::RunState::Completed
        && run.stopped_because.as_deref() == Some(crate::bundle::WRITE_ALLOWANCE_SPENT)
        && run.modules.iter().any(|m| m.id.as_str() == "storage.mixed")
}

/// An interruption can race with dispatch between opening a telemetry
/// window and starting the first attempt. That pass has no progress, so
/// it must be the last one. Earlier agents omitted the workload profile.
pub(crate) fn cycle_count_matches(bundle: &crate::Bundle) -> bool {
    if bundle.run.workload_profile != Some(Profile::Endurance) {
        return true;
    }
    let width = bundle.run.modules.len();
    let intervals = bundle.telemetry.cycle_windows.len();
    let attempts = &bundle.modules;
    if width == 0 {
        return intervals == 0;
    }
    let started = attempts.len().div_ceil(width);
    if intervals == started {
        return true;
    }
    bundle.run.state == darcbench_protocol::RunState::Cancelled
        && intervals.checked_sub(1) == Some(started)
        && attempts.len().is_multiple_of(width)
        && attempts.rchunks(width).next().is_none_or(|previous| {
            !previous.iter().any(|m| m.status == ModuleStatus::Cancelled)
                && previous.iter().any(|m| {
                    matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
                        && !m.metrics.is_empty()
                })
        })
}

/// Each cycle attempts the declared set once, including failed and skipped
/// attempts. An interruption can leave the last cycle unfinished. Never use
/// an untrusted cycle number as an allocation size or loop bound.
fn check_plan(bundle: &crate::Bundle) -> Result<(), InconsistentMetric> {
    use darcbench_protocol::{RunState, ENDURANCE_MAX_MINUTES, ENDURANCE_MIN_MINUTES};
    use std::collections::BTreeMap;

    let run = &bundle.run;
    let complete = run.state == RunState::Completed;
    let mismatch = |module_index, field| InconsistentMetric {
        module_index,
        metric_index: 0,
        field,
    };
    let mut plan = BTreeMap::new();
    for m in &run.modules {
        if plan.insert(m.id.as_str(), &m.version).is_some() {
            return Err(mismatch(0, "run.modules"));
        }
    }
    if plan.is_empty() {
        return if complete || !bundle.modules.is_empty() {
            Err(mismatch(0, "run.modules"))
        } else {
            Ok(())
        };
    }
    let workload = run.workload_profile.unwrap_or(run.profile);
    if run.profile != Profile::Custom && workload != run.profile {
        return Err(mismatch(0, "run.workload_profile"));
    }
    // A legacy custom record does not identify its underlying workload.
    let legacy_custom = run.profile == Profile::Custom && run.workload_profile.is_none();
    let cycling = workload == Profile::Endurance;
    if run.workload_profile.is_some() {
        let valid_duration = match (workload, run.profile, run.cycle_target_minutes) {
            (Profile::Endurance, Profile::Custom, Some(minutes)) => {
                (ENDURANCE_MIN_MINUTES..=ENDURANCE_MAX_MINUTES).contains(&minutes)
            }
            _ => run.cycle_target_minutes == workload.cycle_target_minutes(),
        };
        if !valid_duration {
            return Err(mismatch(0, "run.cycle_target_minutes"));
        }
        let allowed = workload.module_ids_v1();
        let mut ids = run.modules.iter().map(|m| m.id.as_str());
        if run.profile != Profile::Custom {
            if !ids.eq(allowed.iter().copied()) {
                return Err(mismatch(0, "run.modules"));
            }
        } else if matches!(workload, Profile::ReadOnly | Profile::Endurance)
            && ids.any(|id| !allowed.contains(&id))
        {
            return Err(mismatch(0, "run.modules"));
        }
    } else if run.cycle_target_minutes.is_some()
        || run
            .modules
            .iter()
            .any(|m| requires_workload_profile(m.id.as_str(), &m.version))
    {
        return Err(mismatch(0, "run.workload_profile"));
    }
    let mut seen = BTreeSet::new();
    let mut elapsed = 0.0;
    let mut progress = false;
    for (index, m) in bundle.modules.iter().enumerate() {
        let cycle = index / plan.len();
        if index % plan.len() == 0 {
            seen.clear();
            if let Some(minutes) = run.cycle_target_minutes {
                // After two passes, even just the preceding module time
                // can rule out room for another. Leave 1 ms for summation.
                if cycle >= 2
                    && elapsed - 1.0
                        > f64::from(minutes) * 60_000.0 * cycle as f64 / (cycle + 1) as f64
                {
                    return Err(mismatch(index, "run.duration_ms"));
                }
            }
            progress = false;
        }
        // Worker threads may overlap inside a module. The agent dispatches
        // modules sequentially, including failed and interrupted attempts.
        // The run timer, unlike attempt durations, truncates to whole ms.
        if !m.duration_ms.is_finite() || m.duration_ms < 0.0 {
            return Err(mismatch(index, "duration_ms"));
        }
        elapsed += m.duration_ms;
        if elapsed > run.duration_ms as f64 + 1.0 {
            return Err(mismatch(index, "run.duration_ms"));
        }
        if m.cycle as usize != cycle || (cycle > 0 && !cycling && !legacy_custom) {
            return Err(mismatch(index, "cycle"));
        }
        progress |= matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
            && !m.metrics.is_empty();
        // The producer stops after any pass with no measurements, even
        // on a single-pass custom selection. Older records did not sign
        // the underlying profile and retain their original contract.
        if run.workload_profile.is_some()
            && !progress
            && (index + 1).is_multiple_of(plan.len())
            && (complete || index + 1 < bundle.modules.len())
        {
            return Err(mismatch(index + 1 - plan.len(), "run.modules"));
        }
        let id = m.module.id.as_str();
        let Some(version) = plan.get(id) else {
            return Err(mismatch(index, "module.id"));
        };
        if !seen.insert(id)
            || (run.workload_profile.is_some() && m.module.id != run.modules[index % plan.len()].id)
        {
            return Err(mismatch(index, "module.id"));
        }
        if **version != m.module.version {
            return Err(mismatch(index, "module.version"));
        }
    }
    let cycles = bundle.modules.len() / plan.len();
    if complete
        && (cycles == 0
            || !bundle.modules.len().is_multiple_of(plan.len())
            || (cycling && cycles < 2))
    {
        return Err(mismatch(0, "run.modules"));
    }
    if !cycle_count_matches(bundle)
        || (complete
            && !bundle.telemetry.cycle_windows.is_empty()
            && bundle.telemetry.cycle_windows.len() != cycles)
    {
        return Err(mismatch(0, "telemetry"));
    }
    if complete
        && !completed_at_write_allowance(run)
        && run
            .cycle_target_minutes
            .is_some_and(|minutes| !could_finish_endurance(minutes, cycles, run.duration_ms))
    {
        return Err(mismatch(0, "run.duration_ms"));
    }
    Ok(())
}

fn check(
    modules: &[ModuleResult],
    model: Option<&ScoringModel>,
    profile: Profile,
    workload_profile: Option<Profile>,
    inventory: Option<&darcbench_inventory::Inventory>,
) -> Result<EvidenceCounts, InconsistentMetric> {
    let mut counts = EvidenceCounts::default();
    for (module_index, module) in modules.iter().enumerate() {
        let id = module.module.id.as_str();
        let version = module.module.version.as_str();
        // The approximate interval and omitted MAD predated the separate
        // workload profile. A new or unknown producer cannot opt into this
        // exception simply by leaving the profile off the wire.
        let legacy_statistics = workload_profile.is_none()
            && matches!(
                (id, version),
                (
                    "cpu.mixed"
                        | "memory.bandwidth"
                        | "storage.mixed"
                        | "web.static"
                        | "network.transfer"
                        | "php.runtime"
                        | "node.runtime"
                        | "database.oltp"
                        | "database.cache"
                        | "wordpress.site"
                        | "deployment.container",
                    "1.0.0"
                ) | ("cpu.mixed", "1.0.1" | "1.1.0")
                    | ("memory.bandwidth", "1.1.0")
                    | ("storage.mixed", "2.0.0")
            );
        let mut keys = BTreeSet::new();
        for (metric_index, metric) in module.metrics.iter().enumerate() {
            let mismatch = |field| InconsistentMetric {
                module_index,
                metric_index,
                field,
            };
            if !keys.insert(&metric.key) {
                return Err(mismatch("key"));
            }
            // Retention uses the declared direction across cycles. Check it
            // against the same source model that normalises the category.
            if model
                .and_then(|model| model.reference.get(id, &metric.key))
                .is_some_and(|anchor| anchor.direction != metric.direction)
            {
                return Err(mismatch("direction"));
            }
            let summary = &metric.summary;
            if summary.n == 0
                || !summary.min.is_finite()
                || summary.min < 0.0
                || !summary.max.is_finite()
                || !summary.mean.is_finite()
                || summary.mean < 0.0
                || !summary.stddev.is_finite()
                || summary.stddev < 0.0
                || !metric.value.is_finite()
                || metric.value != summary.median
                || !(summary.min..=summary.max).contains(&metric.value)
            {
                return Err(mismatch("summary"));
            }
            if metric.samples.is_empty() {
                if !allows_summary_only(module, metric) {
                    return Err(mismatch("samples"));
                }
                if summary.n > 1 && !summary::plausible(metric) {
                    return Err(mismatch("summary"));
                }
                counts.summary_only_metrics += 1;
                continue;
            }

            // These producers retain unsuccessful attempts as zero. Every
            // successful measured repetition counts, including outliers.
            if metric.samples.iter().any(|s| {
                !s.value.is_finite()
                    || s.value < 0.0
                    || !s.duration_ms.is_finite()
                    || s.duration_ms < 0.0
            }) {
                return Err(mismatch("samples"));
            }
            let values: Vec<_> = metric
                .samples
                .iter()
                .filter(|s| RepetitionRole::of(id, s) == RepetitionRole::Measured)
                .map(|s| s.value)
                .collect();
            // The four producers using failed-attempt markers withhold a
            // timed metric until three measured attempts have succeeded.
            let matches = if legacy_statistics {
                summary_matches_samples(summary, &values)
            } else {
                darcbench_protocol::stats::summarize(&values).as_ref() == Some(summary)
            };
            if (uses_failure_markers(id) && values.len() < 3) || !matches {
                return Err(mismatch("summary"));
            }
            counts.sampled_metrics += 1;
        }
        if matches!((id, version), ("network.transfer", "4.0.0" | "4.0.1"))
            && !network::partial_consistent(module)
        {
            return Err(InconsistentMetric {
                module_index,
                metric_index: 0,
                field: "context.transfer_partial",
            });
        }
        if (id, version) == ("database.cache", "2.2.0") && !cache::consistent(module) {
            return Err(InconsistentMetric {
                module_index,
                metric_index: 0,
                field: "context.cache_trace",
            });
        }
        if (id, version) == ("database.oltp", "2.1.0") && !oltp::partial_consistent(module) {
            return Err(InconsistentMetric {
                module_index,
                metric_index: 0,
                field: "context.pgbench_partial",
            });
        }
        if (id, version) == ("deployment.container", "3.1.0") && !deployment::consistent(module) {
            return Err(InconsistentMetric {
                module_index,
                metric_index: 0,
                field: "context.deployment_trace",
            });
        }
        match module.status {
            ModuleStatus::Failed | ModuleStatus::Cancelled => {
                counts.incomplete_modules += 1;
                continue;
            }
            ModuleStatus::Skipped => {
                counts.unattempted_modules += 1;
                continue;
            }
            ModuleStatus::Completed | ModuleStatus::Degraded => {}
        }
        let workload = workload_profile.unwrap_or(profile);
        if requires_workload_profile(id, version)
            && (module.status == ModuleStatus::Degraded)
                != module.warnings.iter().any(|w| w.code.degrades_result())
        {
            return Err(InconsistentMetric {
                module_index,
                metric_index: 0,
                field: "module.status",
            });
        }
        let io_evidence = match (id, version) {
            (
                "cpu.mixed",
                "1.1.0" | "1.1.1" | "1.1.2" | "1.2.0" | "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0",
            ) => {
                check_sampling(module, module_index, profile, workload_profile)?;
                check_cpu_work(module, module_index)?;
                Ok(())
            }
            ("memory.bandwidth", "3.0.0" | "3.0.1" | "3.1.0" | "3.1.1" | "3.1.2" | "4.0.0") => {
                check_sampling(module, module_index, profile, workload_profile)?;
                memory::check(module, module_index, inventory, workload)?;
                Ok(())
            }
            ("web.static", "2.0.0" | "2.0.1" | "2.1.0" | "2.1.1" | "2.1.2" | "2.2.0")
            | ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0") => {
                io_validation::check(module, profile, workload_profile)
            }
            _ => {
                let Some(rules) = contracts::rules(id, version) else {
                    if (id, version) == ("memory.bandwidth", "2.0.1") {
                        check_sampling(module, module_index, profile, workload_profile)?;
                    }
                    counts.unknown_contract_modules += 1;
                    continue;
                };
                contracts::check(module, module_index, workload, rules)?;
                match (id, version) {
                    ("network.transfer", "3.0.0" | "4.0.0" | "4.0.1") => {
                        network::check(module, workload)
                    }
                    ("database.oltp", "2.0.0" | "2.1.0") => oltp::check(module),
                    ("wordpress.site", "2.0.0" | "2.0.1") => wordpress::check(module),
                    _ => Ok(()),
                }
            }
        };
        io_evidence.map_err(|(key, field)| InconsistentMetric {
            module_index,
            metric_index: module
                .metrics
                .iter()
                .position(|m| m.key == key)
                .unwrap_or(0),
            field,
        })?;
        if let Some(bound) = primary_cv_bound(id) {
            for (metric_index, metric) in module.metrics.iter().enumerate() {
                // These roles were verified by the workload contract above.
                if metric.tail_quantile
                    || (id == "network.transfer"
                        && !matches!(metric.key.as_str(), "download.single" | "download.multi"))
                {
                    continue;
                }
                if metric.summary.is_unstable(bound)
                    && !module.warnings.iter().any(|w| {
                        w.code == darcbench_protocol::metrics::WarningCode::HighVariance
                            && w.metric_key.as_deref() == Some(&metric.key)
                    })
                {
                    return Err(InconsistentMetric {
                        module_index,
                        metric_index,
                        field: "warnings",
                    });
                }
            }
        }
        counts.contract_checked_modules += 1;
    }
    Ok(counts)
}

/// Only used after checking a known version. CPU and memory check their
/// own adaptive schedules. Database summaries are single observations.
fn primary_cv_bound(id: &str) -> Option<f64> {
    match id {
        "storage.mixed"
        | "web.static"
        | "php.runtime"
        | "node.runtime"
        | "deployment.container"
        | "wordpress.site" => Some(0.20),
        "network.transfer" => Some(0.30),
        _ => None,
    }
}

/// Base schedules for the workload versions checked in this file. Do not
/// read the current agent's defaults when interpreting a signed record.
fn schedule(profile: Profile) -> (usize, usize, u64) {
    match profile {
        Profile::Standard | Profile::WebOnly => (2, 7, 300),
        Profile::Deep => (3, 11, 500),
        Profile::Quick | Profile::ReadOnly | Profile::Custom | Profile::Endurance => (1, 5, 200),
    }
}

/// Five write shares per phase, including two extra phases for probes.
/// The preview includes the initial fixture fill separately.
pub(crate) fn storage_rewrites(profile: Profile) -> u64 {
    let (warmups, measured, target_ms) = schedule(profile);
    storage_phase_bytes(target_ms, warmups + measured)
}

fn storage_phase_bytes(target_ms: u64, reps: usize) -> u64 {
    5 * storage_share(target_ms) * (reps as u64 + 2)
}

fn storage_share(target_ms: u64) -> u64 {
    (600 << 20) * target_ms / 1000
}

// Below the preferred 2 GiB size, a k MiB fixture requires both
// 2048 + k <= free_MiB and free_MiB < 8 * (k + 1). The first whole MiB
// satisfying both inequalities is 292, despite the planner's 64 MiB clamp.
pub(crate) const MIN_STORAGE_FIXTURE: u64 = 292 << 20;

pub(crate) fn valid_storage_fixture(bytes: u64) -> bool {
    (MIN_STORAGE_FIXTURE..=2048 << 20).contains(&bytes) && bytes.is_multiple_of(1 << 20)
}

/// Success-only distributions are numbered densely. Recover their true
/// positions only when a checked attempt trace covers this exact series.
pub(crate) fn service_attempts(
    module: &ModuleResult,
    metric: &Metric,
) -> (usize, Option<Vec<usize>>) {
    let id = module.module.id.as_str();
    let version = module.module.version.as_str();
    let Some(contracts::Observation::Duration(requested)) = contracts::rules(id, version)
        .and_then(|rules| rules.iter().find(|r| r.0 == metric.key))
        .map(|r| r.3)
    else {
        return (0, None);
    };
    let missing = requested.saturating_sub(metric.samples.len());
    if missing == 0 || metric.samples.is_empty() {
        return (0, None);
    }
    if !metric
        .samples
        .iter()
        .enumerate()
        .all(|(i, s)| !s.warmup && s.rep as usize == i)
    {
        return (missing, None);
    }
    let positions = match (id, version) {
        ("wordpress.site", "2.0.0" | "2.0.1") => wordpress::positions(module, &metric.key),
        ("deployment.container", "3.1.0") => deployment::positions(module, &metric.key),
        _ => None,
    };
    (
        missing,
        positions.filter(|p| p.len() == metric.samples.len()),
    )
}
/// Fixed contracts for the service, runtime and transfer modules. The CPU,
/// memory, storage and local HTTP checks below already bind every metric to
/// its specific calculation. Keep these rules independent of the mutable
/// catalogue and of the code producing the evidence.
mod contracts {
    use super::RuntimeContract;
    use super::{
        close_positive, schedule, InconsistentMetric, Metric, ModuleResult, ModuleStatus, Profile,
    };
    use darcbench_protocol::{
        metrics::WarningCode,
        stats::{metric_outlier_indices, outlier_indices},
        Direction,
    };

    #[derive(Clone, Copy)]
    pub(super) enum Observation {
        Single,
        Estimated(&'static str),
        Observed(u8),
        Duration(usize),
        Runtime,
        Network,
        Jitter,
    }
    use Observation::*;

    pub(super) type Rule = (&'static str, &'static str, Direction, Observation);

    pub(super) fn rules(id: &str, version: &str) -> Option<&'static [Rule]> {
        use Direction::{HigherIsBetter as Higher, LowerIsBetter as Lower};
        let rules: &'static [Rule] = match (id, version) {
            ("database.cache", "1.0.1" | "2.0.0" | "2.1.0" | "2.2.0") => &[
                ("get.throughput", "ops/s", Higher, Single),
                ("set.throughput", "ops/s", Higher, Single),
                ("incr.throughput", "ops/s", Higher, Single),
                ("pipelined.throughput", "ops/s", Higher, Single),
                ("roundtrip.unloaded_mean", "ms", Lower, Single),
                ("roundtrip.unloaded_max", "ms", Lower, Single),
            ],
            ("database.oltp", _) => super::oltp::rules(version)?,
            ("deployment.container", "1.0.1" | "1.0.2" | "2.0.0" | "2.0.1" | "3.0.0" | "3.1.0") => {
                &[
                    ("build.uncached", "s", Lower, Single),
                    ("build.cached", "s", Lower, Single),
                    ("cache.speedup", "x", Higher, Single),
                    ("image.save", "MiB/s", Higher, Single),
                    ("image.load", "MiB/s", Higher, Single),
                    ("startup.cold", "ms", Lower, Duration(7)),
                    ("health.to_serving", "ms", Lower, Duration(5)),
                ]
            }
            ("network.transfer", "3.0.0" | "4.0.0" | "4.0.1") => &[
                ("dns_resolve.mean", "ms", Lower, Network),
                ("tcp_connect.mean", "ms", Lower, Network),
                ("tcp_connect.jitter", "ms", Lower, Jitter),
                ("tls_handshake.mean", "ms", Lower, Network),
                ("ttfb.mean", "ms", Lower, Network),
                ("download.single", "Mbit/s", Higher, Network),
                ("download.multi", "Mbit/s", Higher, Network),
            ],
            ("node.runtime", _) if RuntimeContract::lookup(id, version).is_some() => &[
                ("json.stringify", "ops/s", Higher, Runtime),
                ("json.parse", "ops/s", Higher, Runtime),
                ("ssr.render", "ops/s", Higher, Runtime),
                ("crypto.hash", "ops/s", Higher, Runtime),
                ("async.fileio", "ops/s", Higher, Runtime),
                ("module.load", "ops/s", Higher, Runtime),
                ("startup.cold", "ms", Lower, Runtime),
            ],
            ("php.runtime", _) if RuntimeContract::lookup(id, version).is_some() => &[
                ("json.encode", "ops/s", Higher, Runtime),
                ("json.decode", "ops/s", Higher, Runtime),
                ("array.ops", "ops/s", Higher, Runtime),
                ("template.render", "ops/s", Higher, Runtime),
                ("hash.sha256", "ops/s", Higher, Runtime),
                ("hash.password", "ops/s", Higher, Runtime),
                ("startup.cold", "ms", Lower, Runtime),
            ],
            ("wordpress.site", "1.0.1" | "1.0.2" | "1.1.0" | "2.0.0" | "2.0.1") => &[
                ("origin.cold", "ms", Lower, Single),
                ("origin.warm", "ms", Lower, Duration(9)),
                ("database.archive", "ms", Lower, Duration(9)),
                ("origin.capacity", "req/s", Higher, Single),
                ("admin.dashboard", "ms", Lower, Duration(9)),
            ],
            _ => return None,
        };
        Some(rules)
    }

    pub(super) fn withheld(module: &ModuleResult, key: &str) -> bool {
        module.status == ModuleStatus::Degraded
            && module.warnings.iter().any(|w| {
                w.code == WarningCode::ValidationFailed && w.metric_key.as_deref() == Some(key)
            })
    }

    // Some phases produce two observations or fail before the dependent
    // phase can start. A warning about another metric cannot excuse a gap.
    fn omission_allowed(module: &ModuleResult, key: &str, kind: Observation) -> bool {
        let absent = |k| module.metric(k).is_none() && withheld(module, k);
        match (key, kind) {
            // Each verifier reconstructs exactly which series can be emitted.
            (_, Network | Jitter | Observed(_)) => true,
            ("origin.cold", _) => false,
            ("roundtrip.unloaded_max", _) => absent("roundtrip.unloaded_mean"),
            ("build.cached", _) if matches!(module.module.version.as_str(), "3.0.0" | "3.1.0") => {
                absent("build.uncached") || withheld(module, key)
            }
            ("cache.speedup", _) if matches!(module.module.version.as_str(), "3.0.0" | "3.1.0") => {
                absent("build.uncached") || absent("build.cached")
            }
            ("build.cached", _) => absent("build.uncached"),
            ("cache.speedup", _) => absent("build.uncached") || withheld(module, key),
            ("health.to_serving", _) => absent("startup.cold") || withheld(module, key),
            (_, Estimated(mean)) => absent(mean) || withheld(module, key),
            _ => withheld(module, key),
        }
    }

    /// Check the successes retained by the site and deployment modules.
    /// Positions in these distributions enumerate successes, not attempts.
    fn durations(module: &ModuleResult, metric: &Metric, requested: usize) -> bool {
        let n = metric.samples.len();
        let values: Vec<_> = metric.samples.iter().map(|s| s.value).collect();
        (requested.div_ceil(2)..=requested).contains(&n)
            && (n == requested || withheld(module, &metric.key))
            && metric
                .samples
                .iter()
                .enumerate()
                .all(|(i, s)| !s.warmup && s.rep as usize == i && s.value == s.duration_ms)
            && metric.outliers == outlier_indices(&values, 3.5)
    }

    const FILE_OPS: u64 = 8192;

    /// Cold start has no script checksum. For these checked workloads a
    /// wrong checksum already made that invocation fail and stream zero.
    pub(super) fn can_disagree(module: &ModuleResult, key: &str) -> bool {
        match key {
            "startup.cold" | "hash.password" => false,
            "async.fileio" | "module.load" => {
                !RuntimeContract::lookup(module.module.id.as_str(), module.module.version.as_str())
                    .is_some_and(RuntimeContract::calibrated)
            }
            _ => true,
        }
    }

    /// A failed script streams zero. Other invocations keep the calibrated
    /// count across repetitions and time cold starts in batches of eight.
    pub(super) fn runtime_sample(
        module: &ModuleResult,
        key: &str,
        value: f64,
        duration_ms: f64,
        iterations: &mut Option<f64>,
    ) -> bool {
        if value == 0.0 {
            return true;
        }
        if key == "startup.cold" {
            return close_positive(value, duration_ms / 8.0);
        }
        let count = value * (duration_ms / 1000.0);
        let expected = *iterations.get_or_insert_with(|| count.round());
        let limit = if key == "async.fileio" && !can_disagree(module, key) {
            FILE_OPS
        } else {
            1 << 24
        };
        (1.0..=limit as f64).contains(&expected) && close_positive(count, expected)
    }

    fn runtime(module: &ModuleResult, metric: &Metric, workload: Profile) -> bool {
        let (warm, reps, _) = schedule(workload);
        let samples = &metric.samples;
        if samples.len() != warm + reps || metric.outliers != metric_outlier_indices(samples, 3.5) {
            return false;
        }
        let warned = withheld(module, &metric.key);
        let mut iterations = None;
        for (index, s) in samples.iter().enumerate() {
            let warmup = index < warm;
            let rep = if warmup { index } else { index - warm };
            if s.warmup != warmup
                || s.rep as usize != rep
                || (!warmup && (s.value == 0.0 || s.duration_ms < 20.0) && !warned)
            {
                return false;
            }
            if !runtime_sample(module, &metric.key, s.value, s.duration_ms, &mut iterations) {
                return false;
            }
        }
        // The cost and amount of work are testable directly. There is no
        // universal speed ratio between unrelated interpreter operations.
        let (shape, size, check, units) =
            match (metric.key.as_str(), module.module.version.as_str()) {
                // The first development builds of PHP 1.0.1 recorded the
                // configured cost only. Check any supplied work evidence.
                ("hash.password", "1.0.1") if !module.context.contains_key("bcrypt_check") => {
                    return module
                        .context
                        .get("bcrypt_cost")
                        .and_then(serde_json::Value::as_u64)
                        == Some(8);
                }
                ("hash.password", _) => ("bcrypt_cost", 8, "bcrypt_check", 60 + 256 * 48 + 56),
                ("module.load", _) if !can_disagree(module, &metric.key) => {
                    ("module_tree_size", 64, "module_load_check", 64 * 48)
                }
                _ => return true,
            };
        let Some(n) = iterations.map(|n| n as u64) else {
            return false;
        };
        module
            .context
            .get(shape)
            .and_then(serde_json::Value::as_u64)
            == Some(size)
            && module
                .context
                .get(check)
                .is_some_and(|v| v["iterations"] == n && v["checksum"] == n * units)
    }

    pub(super) fn php_batch(trace: &serde_json::Value, target: f64) -> Option<(u64, f64)> {
        let result = super::confirmed_batch(trace.get("probes")?, target)?;
        (trace.get("iterations_per_rep")?.as_u64()? == result.0).then_some(result)
    }
    fn php_calibration(module: &ModuleResult, workload: Profile, rules: &[Rule]) -> bool {
        let Some(map) = module
            .context
            .get("calibration")
            .and_then(|m| m.as_object())
        else {
            return false;
        };
        if map.len() + 1 != rules.len() {
            return false;
        }
        let mut elapsed_ms = module
            .metrics
            .iter()
            .flat_map(|m| &m.samples)
            .map(|s| s.duration_ms)
            .sum::<f64>();
        for &(key, _, _, _) in rules {
            if key == "startup.cold" {
                continue;
            }
            let Some((n, ms)) = map
                .get(key)
                .and_then(|trace| php_batch(trace, schedule(workload).2 as f64))
            else {
                return false;
            };
            elapsed_ms += ms;
            if let Some(metric) = module.metric(key) {
                if metric.samples.iter().any(|s| {
                    s.value != 0.0 && !close_positive(s.value * (s.duration_ms / 1000.0), n as f64)
                }) {
                    return false;
                }
            }
        }
        module.duration_ms.is_finite() && elapsed_ms <= module.duration_ms * (1.0 + 1e-12)
    }

    /// Node v2 and later calibrate file I/O independently of interpreter startup. Replay
    /// the bounded search from the signed probe timings and account for all
    /// scheduled attempts, including failed ones. This is a logical payload
    /// reservation. It cannot establish the physical bytes written by a device.
    pub(super) fn node_batch(module: &ModuleResult, workload: Profile) -> Option<(u64, f64)> {
        const PAYLOAD: u64 = 4096;
        let (warm, measured, target) = schedule(workload);
        let plan = module.context.get("async_fileio")?;
        let probes = plan["calibration"]
            .as_array()
            .filter(|p| (1..=14).contains(&p.len()))?;
        if plan["payload_bytes"] != PAYLOAD || plan["max_ops_per_invocation"] != FILE_OPS {
            return None;
        }
        let mut n = 1_u64;
        let mut probed = 0_u64;
        let mut elapsed_ms = 0.0;
        let target = target as f64;
        for (index, probe) in probes.iter().enumerate() {
            let ms = probe["elapsed_ms"]
                .as_f64()
                .filter(|ms| ms.is_finite() && *ms > 0.0)?;
            if probe["iterations"] != n {
                return None;
            }
            probed += n;
            elapsed_ms += ms;
            if ms >= target / 4.0 || n == FILE_OPS {
                let selected = ((n as f64 * (target / ms)).round() as u64).clamp(1, FILE_OPS);
                let expected = PAYLOAD * (probed + selected * (warm + measured) as u64);
                return (index + 1 == probes.len()
                    && plan["iterations_per_rep"] == selected
                    && plan["planned_payload_bytes"] == expected)
                    .then_some((selected, elapsed_ms));
            }
            let growth = (target / 4.0 / ms).clamp(2.0, 16.0);
            n = ((n as f64 * growth) as u64).min(FILE_OPS);
        }
        None
    }

    fn resident_watch(module: &ModuleResult, limit: u64) -> bool {
        let Some(watch) = module
            .context
            .get("resident_watch")
            .and_then(|v| v.as_object())
        else {
            return false;
        };
        let number = |key: &str| watch.get(key).and_then(|v| v.as_u64());
        // There is only one child at a time. The first observation for
        // each invocation is due after one complete interval.
        let minimum = number("observations")
            .zip(number("unavailable"))
            .and_then(|(a, b)| a.checked_add(b))
            .and_then(|reads| reads.checked_mul(50));
        watch.len() == 4
            && number("interval_ms") == Some(50)
            && number("limit_bytes") == Some(limit)
            && module.duration_ms.is_finite()
            && minimum.is_some_and(|ms| ms as f64 <= module.duration_ms * (1.0 + 1e-12))
    }

    fn node_file_budget(module: &ModuleResult, workload: Profile) -> bool {
        let Some((selected, probe_ms)) = node_batch(module, workload) else {
            return false;
        };
        let samples_ms: f64 = module
            .metrics
            .iter()
            .flat_map(|m| &m.samples)
            .map(|s| s.duration_ms)
            .sum();
        module.duration_ms.is_finite()
            && probe_ms + samples_ms <= module.duration_ms * (1.0 + 1e-12)
            && module.metric("async.fileio").is_none_or(|m| {
                m.samples.iter().all(|s| {
                    s.value == 0.0
                        || close_positive(s.value * (s.duration_ms / 1000.0), selected as f64)
                })
            })
    }
    /// A GET on an empty cache also returns a rate. Require the producer's
    /// exact phase accounting before accepting either hit-rate measurement.
    fn cache_reads(module: &ModuleResult) -> bool {
        use serde_json::Value;
        let context = &module.context;
        let text = |key: &str| context.get(key).and_then(Value::as_str);
        if context.get("preloaded_keys").and_then(Value::as_u64) != Some(10_000)
            || text("clients") != Some("50")
            || text("requests_per_command") != Some("100000")
            || text("value_bytes") != Some("64")
            || text("keyspace") != Some("10000")
            || text("pipeline_depth") != Some("16")
        {
            return false;
        }
        let Some(count) = text("roundtrip_probe_samples").and_then(|n| n.parse::<u64>().ok())
        else {
            return false;
        };
        if (count > 0) != module.metric("roundtrip.unloaded_mean").is_some() {
            return false;
        }
        let Some(phases) = context.get("read_phases").and_then(Value::as_object) else {
            return false;
        };
        phases.len() == 2
            && ["get.throughput", "pipelined.throughput"]
                .into_iter()
                .all(|key| {
                    let Some(phase) = phases.get(key) else {
                        return false;
                    };
                    let Some(metric) = module.metric(key) else {
                        return false;
                    };
                    phase["hits"].as_u64() == Some(100_000)
                        && phase["misses"].as_u64() == Some(0)
                        && phase["ops_per_second"].as_f64() == Some(metric.value)
                })
    }

    fn paired(module: &ModuleResult) -> bool {
        let value = |k| module.metric(k).map(|m| m.value);
        match module.module.id.as_str() {
            "database.cache" => match (
                value("roundtrip.unloaded_mean"),
                value("roundtrip.unloaded_max"),
            ) {
                (Some(mean), Some(max)) => mean <= max,
                (None, None) => true,
                _ => false,
            },
            "deployment.container" => {
                if matches!(module.module.version.as_str(), "3.0.0" | "3.1.0")
                    && value("image.save").is_some()
                    && value("build.uncached").is_none()
                {
                    return false;
                }
                if value("image.load").is_some() && value("image.save").is_none() {
                    return false;
                }
                match (
                    value("build.uncached"),
                    value("build.cached"),
                    value("cache.speedup"),
                ) {
                    (Some(cold), Some(warm), Some(ratio)) => {
                        (matches!(module.module.version.as_str(), "3.0.0" | "3.1.0")
                            || warm <= cold)
                            && close_positive(ratio, cold / warm)
                    }
                    (Some(_), None, None) => {
                        matches!(module.module.version.as_str(), "3.0.0" | "3.1.0")
                    }
                    (Some(cold), Some(warm), None) => {
                        !matches!(module.module.version.as_str(), "3.0.0" | "3.1.0") && warm > cold
                    }
                    (None, None, None) => true,
                    _ => false,
                }
            }
            _ => true,
        }
    }

    pub(super) fn check(
        module: &ModuleResult,
        module_index: usize,
        workload: Profile,
        rules: &[Rule],
    ) -> Result<(), InconsistentMetric> {
        let id = module.module.id.as_str();
        let version = module.module.version.as_str();
        let issue = |metric_index, field| InconsistentMetric {
            module_index,
            metric_index,
            field,
        };
        if matches!(id, "node.runtime" | "php.runtime" | "network.transfer")
            && module
                .context
                .get("workload_version")
                .and_then(|v| v.as_str())
                != Some(version)
        {
            return Err(issue(0, "context.workload_version"));
        }
        for (i, m) in module.metrics.iter().enumerate() {
            let Some(&(_, unit, direction, kind)) = rules.iter().find(|r| r.0 == m.key) else {
                return Err(issue(i, "key"));
            };
            if m.unit != unit {
                return Err(issue(i, "unit"));
            }
            if m.direction != direction {
                return Err(issue(i, "direction"));
            }
            if m.tail_quantile != matches!(kind, Estimated(_) | Observed(95 | 99)) {
                return Err(issue(i, "tail_quantile"));
            }
            if m.measures_dispersion != matches!(kind, Jitter) {
                return Err(issue(i, "measures_dispersion"));
            }
            let valid = match kind {
                Single | Observed(_) => {
                    m.samples.is_empty()
                        && (m.value > 0.0
                            || matches!(
                                m.key.as_str(),
                                "roundtrip.unloaded_mean"
                                    | "roundtrip.unloaded_max"
                                    | "origin.cold"
                            ))
                }
                Estimated(mean) => {
                    m.samples.is_empty() && module.metric(mean).is_some_and(|p| p.value <= m.value)
                }
                Duration(n) => durations(module, m, n),
                Runtime => runtime(module, m, workload),
                Network | Jitter => true,
            };
            if !valid {
                return Err(issue(i, "samples"));
            }
        }
        if !super::sandbox::consistent(module) {
            return Err(issue(0, "context.sandbox"));
        }
        if matches!(
            (id, version),
            ("database.cache", "2.0.0" | "2.1.0" | "2.2.0")
        ) && !cache_reads(module)
        {
            return Err(issue(0, "context.read_phases"));
        }
        if matches!((id, version), ("database.cache", "2.0.0" | "2.1.0"))
            && !super::cache::historical_clock(module)
        {
            return Err(issue(0, "cache.duration"));
        }
        let contract = RuntimeContract::lookup(id, version);
        if contract.is_some_and(RuntimeContract::startup_wait) {
            let valid = match module
                .context
                .get("startup_wait_method")
                .and_then(|v| v.as_str())
            {
                Some("pidfd_poll" | "waitid_250us") => true,
                Some("mixed") => withheld(module, "startup.cold"),
                Some("unobserved") => module.metric("startup.cold").is_none(),
                _ => false,
            };
            if !valid {
                return Err(issue(0, "context.startup_wait_method"));
            }
        }
        if let Some(RuntimeContract::ResidentWatch(limit)) = contract {
            if !resident_watch(module, limit) {
                return Err(issue(0, "context.resident_watch"));
            }
        }
        if contract.is_some_and(RuntimeContract::calibrated) {
            if id == "node.runtime" && !node_file_budget(module, workload) {
                return Err(issue(0, "context.async_fileio"));
            }
            if id == "php.runtime" && !php_calibration(module, workload, rules) {
                return Err(issue(0, "context.calibration"));
            }
        }
        if !paired(module)
            || rules.iter().any(|&(key, _, _, kind)| {
                module.metric(key).is_none() && !omission_allowed(module, key, kind)
            })
        {
            return Err(issue(0, "metrics"));
        }
        Ok(())
    }
}

/// Missing repetitions are meaningful only for producers that never recorded
/// them. In particular, deleting a CPU metric's samples must fail validation.
fn allows_summary_only(module: &ModuleResult, metric: &Metric) -> bool {
    let version = module.module.version.as_str();
    let summary = &metric.summary;
    match (module.module.id.as_str(), metric.key.as_str()) {
        // Jitter summarises one spread per reachable path. A single path or
        // zero spread is possible, even on a successful network run.
        ("network.transfer", "tcp_connect.jitter") => {
            summary.n > 1 || summary_matches_samples(summary, &[metric.value])
        }
        ("network.transfer", "dns_resolve.mean" | "tls_handshake.mean" | "ttfb.mean") => {
            summary.n >= 3 && matches!(version, "1.0.0" | "2.0.0")
        }
        ("web.static", "latency.small_p99") => summary.n >= 3 && version == "1.0.0",
        ("storage.mixed", "latency_read_4k.p99" | "latency_write_4k.p99") => {
            summary.n > 1 && version == "1.0.0"
        }
        // These phases publish a single observation and make no variance claim.
        ("database.oltp" | "database.cache", _)
        | ("wordpress.site", "origin.cold" | "origin.capacity")
        | (
            "deployment.container",
            "build.uncached" | "build.cached" | "cache.speedup" | "image.save" | "image.load",
        ) => {
            summary.n == 1
                && summary.min == metric.value
                && summary.max == metric.value
                && summary.mean == metric.value
                && summary.stddev == 0.0
                && summary.cv.is_none()
                && summary.mad.is_none()
                && summary.ci95.is_none()
                && metric.outliers.is_empty()
        }
        _ => false,
    }
}

/// Replay the schedule for complete CPU and memory results. The publication
/// profile can be Custom when a subset of a named workload was requested.
/// These schedules are pinned to their producing versions. The reporting
/// crate must not silently reinterpret old records if new profiles change.
fn check_sampling(
    module: &ModuleResult,
    module_index: usize,
    profile: Profile,
    workload_profile: Option<Profile>,
) -> Result<(), InconsistentMetric> {
    use darcbench_protocol::stats::{metric_outlier_indices, summarize};
    use serde_json::Value;

    let mismatch = |field| InconsistentMetric {
        module_index,
        metric_index: 0,
        field,
    };
    if module.context.contains_key("diagnostic") {
        return Err(mismatch("context.diagnostic"));
    }
    let workload = workload_profile.unwrap_or(profile);
    if profile != Profile::Custom && workload != profile {
        return Err(mismatch("context.sampling"));
    }
    let (warmups, base, target_ms) = schedule(workload);
    if confirmed_kernel(module)
        && (module
            .context
            .get("calibration_policy")
            .and_then(Value::as_str)
            != Some("confirm_threshold_v1")
            || module.context.calibration_len() != Some(module.metrics.len()))
    {
        return Err(mismatch("context.calibration_probes"));
    }
    use kernel_stream::STABILITY_BOUND as BOUND;
    let adaptive = kernel_stream::adaptive(workload);
    let max = if adaptive { 2 * base } else { base };
    let policy = module
        .context
        .get("sampling")
        .ok_or_else(|| mismatch("context.sampling"))?;
    if policy.get("base_reps").and_then(Value::as_u64) != Some(base as u64)
        || policy.get("max_reps").and_then(Value::as_u64) != Some(max as u64)
        || policy.get("stability_bound") != Some(&serde_json::json!(adaptive.then_some(BOUND)))
    {
        return Err(mismatch("context.sampling"));
    }
    if matches!(
        module.module.version.as_str(),
        "1.1.1"
            | "1.1.2"
            | "1.2.0"
            | "1.2.1"
            | "2.0.0"
            | "3.0.0"
            | "3.0.1"
            | "3.1.0"
            | "3.1.1"
            | "3.1.2"
            | "4.0.0"
    ) && module.context.get("target_rep_ms").and_then(Value::as_u64) != Some(target_ms)
    {
        return Err(mismatch("context.target_rep_ms"));
    }
    let extended = policy
        .get("extended")
        .and_then(Value::as_object)
        .ok_or_else(|| mismatch("context.sampling.extended"))?;
    let mut extension_count = 0;
    let mut sampled_ms = 0.0;
    // CPU 1.1.0 shipped two layouts. In b9037c1 repetitions were numbered
    // continuously but outliers indexed the measured slice. From 5ae5b89
    // onward, numbering resets after warm-up and outliers index the entire
    // sample vector. Select one layout for the whole module, including
    // extensions. Never rewrite the signed samples.
    let early_cpu = workload_profile.is_none()
        && module.module.id.as_str() == "cpu.mixed"
        && module.module.version == "1.1.0"
        && module
            .metrics
            .first()
            .and_then(|m| m.samples.get(warmups))
            .is_some_and(|s| s.rep as usize == warmups);
    for (metric_index, metric) in module.metrics.iter().enumerate() {
        let mismatch = |field| InconsistentMetric {
            module_index,
            metric_index,
            field,
        };
        let samples = &metric.samples;
        if !(warmups + base..=warmups + max).contains(&samples.len())
            || samples.iter().enumerate().any(|(i, sample)| {
                let warmup = i < warmups;
                sample.duration_ms <= 0.0
                    || sample.warmup != warmup
                    || sample.rep as usize != (if warmup || early_cpu { i } else { i - warmups })
            })
        {
            return Err(mismatch("samples"));
        }
        sampled_ms += calibration_floor_ms(module, &metric.key, workload)
            .ok_or_else(|| mismatch("context.calibration_probes"))?;
        sampled_ms += samples.iter().map(|sample| sample.duration_ms).sum::<f64>();
        let initial: Vec<_> = samples[warmups..warmups + base]
            .iter()
            .map(|sample| sample.value)
            .collect();
        let summary = summarize(&initial).ok_or_else(|| mismatch("samples"))?;
        let extend = adaptive && summary.is_unstable(BOUND);
        if samples.len() != warmups + if extend { max } else { base } {
            return Err(mismatch("samples"));
        }
        let indexed = if early_cpu {
            &samples[warmups..]
        } else {
            samples
        };
        if metric.outliers != metric_outlier_indices(indexed, 3.5) {
            return Err(mismatch("outliers"));
        }
        if matches!(
            module.module.version.as_str(),
            "1.1.1"
                | "1.1.2"
                | "1.2.0"
                | "1.2.1"
                | "2.0.0"
                | "3.0.0"
                | "3.0.1"
                | "3.1.0"
                | "3.1.1"
                | "3.1.2"
                | "4.0.0"
        ) {
            use darcbench_protocol::metrics::WarningCode;
            let warned = |code| {
                module.status == ModuleStatus::Degraded
                    && module.warnings.iter().any(|w| {
                        w.code == code && w.metric_key.as_deref() == Some(metric.key.as_str())
                    })
            };
            if (metric.summary.is_unstable(BOUND) && !warned(WarningCode::HighVariance))
                || (samples[warmups..].iter().any(|s| s.duration_ms < 20.0)
                    && !warned(WarningCode::ValidationFailed))
            {
                return Err(mismatch("warnings"));
            }
        }
        if extend {
            let record = extended
                .get(&metric.key)
                .ok_or_else(|| mismatch("context.sampling.extended"))?;
            let agrees = |key: &str, expected: Option<f64>| {
                record
                    .get(key)
                    .and_then(Value::as_f64)
                    .zip(expected)
                    .is_some_and(|(found, value)| close_positive(found, value))
            };
            if record.get("additional_reps").and_then(Value::as_u64) != Some(base as u64)
                || !agrees("initial_cv", summary.cv)
                || !agrees("initial_relative_mad", summary.relative_mad())
            {
                return Err(mismatch("context.sampling.extended"));
            }
            extension_count += 1;
        }
    }
    // CPU and memory repetitions run sequentially, across all shapes.
    if !module.duration_ms.is_finite() || sampled_ms > module.duration_ms * (1.0 + 1e-12) {
        return Err(mismatch("duration_ms"));
    }
    if extended.len() != extension_count {
        return Err(mismatch("context.sampling.extended"));
    }
    Ok(())
}

fn close_positive(rate: f64, expected: f64) -> bool {
    expected.is_finite()
        && expected > 0.0
        && rate > 0.0
        && (rate - expected).abs() <= 1e-12 * expected
}

/// CPU v1 through v4 credit the same units per iteration. Implementation
/// changes across majors require separate baselines.
/// Recover each rate independently, including warm-ups, using the measured
/// common window. This checks arithmetic, not whether the work actually ran.
fn check_cpu_work(module: &ModuleResult, module_index: usize) -> Result<(), InconsistentMetric> {
    use darcbench_protocol::metrics::Direction;

    let mismatch = |field| InconsistentMetric {
        module_index,
        metric_index: 0,
        field,
    };
    let context = &module.context;
    let threads = context
        .get("threads")
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .ok_or_else(|| mismatch("context.threads"))?;
    if context.get("shape_single_threads").and_then(|v| v.as_u64()) != Some(1) {
        return Err(mismatch("context.shape_single_threads"));
    }
    if context.get("workload_version").and_then(|v| v.as_str())
        != Some(module.module.version.as_str())
    {
        return Err(mismatch("context.workload_version"));
    }
    let calibration = context
        .get("calibration")
        .and_then(|v| v.as_object())
        .filter(|v| v.len() == 10)
        .ok_or_else(|| mismatch("context.calibration"))?;
    if module.metrics.len() != 10 {
        return Err(mismatch("metrics"));
    }

    if matches!(
        module.module.version.as_str(),
        "1.1.1" | "1.1.2" | "1.2.0" | "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0"
    ) && context.get("timing").and_then(|v| v.as_str())
        != Some("wall_clock_including_worker_launch_and_join")
    {
        return Err(mismatch("context.timing"));
    }
    let mut scaling = 0.0;
    for (metric_index, metric) in module.metrics.iter().enumerate() {
        let mismatch = |field| InconsistentMetric {
            module_index,
            metric_index,
            field,
        };
        let (workload, shape) = metric.key.split_once('.').ok_or_else(|| mismatch("key"))?;
        let (_, unit, per_iteration) = kernel_stream::CPU
            .into_iter()
            .find(|&(name, _, _)| name == workload)
            .ok_or_else(|| mismatch("key"))?;
        if metric.unit != unit {
            return Err(mismatch("unit"));
        }
        if metric.direction != Direction::HigherIsBetter
            || metric.measures_dispersion
            || metric.tail_quantile
        {
            return Err(mismatch("direction"));
        }
        let workers = match shape {
            "single" => 1,
            "multi" => {
                let single = module
                    .metric(&format!("{workload}.single"))
                    .ok_or_else(|| mismatch("key"))?;
                scaling += metric.value / (single.value * threads as f64);
                threads
            }
            _ => return Err(mismatch("key")),
        };
        let iterations = calibration
            .get(&format!("{}.iterations", metric.key))
            .and_then(|v| v.as_u64())
            .filter(|n| (1..=kernel_stream::MAX_BATCH).contains(n))
            .ok_or_else(|| mismatch("context.calibration"))?;
        let work = per_iteration * workers as f64 * iterations as f64;
        for sample in &metric.samples {
            if sample.duration_ms <= 0.0
                || !close_positive(sample.value, work * 1000.0 / sample.duration_ms)
            {
                return Err(mismatch("samples"));
            }
        }
    }
    let efficiency = context.get("scaling_efficiency");
    if (threads == 1 && efficiency.is_some())
        || (threads > 1
            && !efficiency
                .and_then(|v| v.as_f64())
                .is_some_and(|value| close_positive(value, scaling / 5.0)))
    {
        return Err(mismatch("context.scaling_efficiency"));
    }
    Ok(())
}

/// Replay complete I/O modules from bounded phase records. No target, origin
/// or fixture is opened during verification. The constants are those of the
/// named workload versions, independent of the current executable catalogue.
mod io_validation {
    use super::close_positive;
    use darcbench_protocol::{
        metrics::{ModuleStatus, WarningCode},
        stats::{metric_outlier_indices, outlier_indices, summarize},
        Direction, MetricSample, ModuleResult, Profile,
    };
    use serde::Deserialize;
    use serde_json::Value;

    type Issue = (&'static str, &'static str);
    type Result<T> = std::result::Result<T, Issue>;
    const BAD_PLAN: Issue = ("", "context.plan");
    const TICK_MS: f64 = 1e-6;

    fn same(a: f64, b: f64) -> bool {
        (a == 0.0 && b == 0.0) || close_positive(a, b)
    }

    fn fits(value: f64, limit: f64) -> bool {
        value.is_finite()
            && value >= 0.0
            && limit.is_finite()
            && (value <= limit || same(value, limit))
    }

    fn warned(m: &ModuleResult, key: Option<&str>, code: WarningCode) -> bool {
        m.status == ModuleStatus::Degraded
            && m.warnings
                .iter()
                .any(|w| w.code == code && w.metric_key.as_deref() == key)
    }

    /// A compact witness for the nearest-rank order statistic. With ties the
    /// rank can fall anywhere in the equal group. Nonnegative observations
    /// below or above the candidate constrain the sum in both directions.
    fn plausible_tail(n: u64, value: f64, less: u64, equal: u64, sum: f64, window: f64) -> bool {
        if n == 0 {
            return less == 0 && equal == 0 && value == 0.0 && sum == 0.0;
        }
        let rank = (99 * n).div_ceil(100);
        if less >= rank
            || equal > n - less
            || less + equal < rank
            || !fits(value, window)
            || ((value > 0.0 || less != 0) && !fits(TICK_MS, value))
        {
            return false;
        }
        let above = n - less - equal;
        // Both producers time each operation with Duration. Groups strictly
        // above and below the observed value differ by at least a nanosecond.
        // Allow for round-off when summing n converted durations.
        let slack = 1.0 + 2.0 * n as f64 * f64::EPSILON;
        (above == 0 || fits(value + TICK_MS, window))
            && fits(
                value * (n - less) as f64 + TICK_MS * above as f64,
                sum * slack,
            )
            && fits(
                sum + TICK_MS * less as f64,
                (value * (n - above) as f64 + window * above as f64) * slack,
            )
    }

    struct Plan<'m> {
        module: &'m ModuleResult,
        warmups: usize,
        measured: usize,
        target_ms: u64,
    }

    impl Plan<'_> {
        fn reps(&self) -> usize {
            self.warmups + self.measured
        }

        fn phase(&self, index: usize) -> (u32, bool) {
            let warmup = index < self.warmups;
            let rep = if warmup { index } else { index - self.warmups };
            (rep as u32, warmup)
        }

        /// Match every stored repetition to its context, including failures.
        /// A withheld series must carry the producer's validation warning.
        fn series(
            &self,
            key: &'static str,
            unit: &str,
            direction: Direction,
            tail: bool,
            expected: &[MetricSample],
            publish: bool,
        ) -> Result<()> {
            let metric = self.module.metric(key);
            if !publish {
                return if metric.is_none()
                    && warned(self.module, Some(key), WarningCode::ValidationFailed)
                {
                    Ok(())
                } else {
                    Err((key, "samples"))
                };
            }
            let metric = metric.ok_or((key, "samples"))?;
            if metric.direction != direction
                || metric.measures_dispersion
                || metric.tail_quantile != tail
            {
                return Err((key, "direction"));
            }
            if metric.unit != unit {
                return Err((key, "unit"));
            }
            if metric.samples.len() != expected.len()
                || metric.samples.iter().zip(expected).any(|(found, wanted)| {
                    found.rep != wanted.rep
                        || found.warmup != wanted.warmup
                        || !same(found.duration_ms, wanted.duration_ms)
                        || !same(found.value, wanted.value)
                })
            {
                return Err((key, "samples"));
            }
            let outliers = if tail && self.module.module.id.as_str() == "storage.mixed" {
                outlier_indices(
                    &metric.samples.iter().map(|s| s.value).collect::<Vec<_>>(),
                    3.5,
                )
            } else {
                metric_outlier_indices(&metric.samples, 3.5)
            };
            if outliers != metric.outliers {
                return Err((key, "outliers"));
            }
            Ok(())
        }
    }

    pub(super) fn check(
        module: &ModuleResult,
        profile: Profile,
        workload: Option<Profile>,
    ) -> Result<()> {
        let workload = workload.unwrap_or(profile);
        if profile != Profile::Custom && profile != workload {
            return Err(BAD_PLAN);
        }
        if module
            .context
            .get("workload_version")
            .and_then(Value::as_str)
            != Some(module.module.version.as_str())
        {
            return Err(("", "context.workload_version"));
        }
        let (warmups, measured, target_ms) = super::schedule(workload);
        let plan = Plan {
            module,
            warmups,
            measured,
            target_ms,
        };
        let elapsed = if module.module.id.as_str() == "web.static" {
            web::check(&plan)?
        } else {
            storage::check(&plan)?
        };
        // Probe and warm-up time counts. Two summaries of the same latency
        // phase share a single window and must not be charged twice.
        if !fits(elapsed, module.duration_ms) {
            return Err(("", "duration_ms"));
        }
        Ok(())
    }

    pub(super) mod storage;
    pub(super) mod web;
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
pub(crate) mod contract_tests {
    use super::{
        contracts::{rules, Observation::*},
        io_tests::{constant, inspect, result, warn},
        tests::frozen_fixture,
        *,
    };
    use darcbench_protocol::{metrics::WarningCode, stats::summarize, Direction};
    use serde_json::{json, Value};

    const CATALOGUES: [&str; 11] = [
        include_str!("../../../benchmarks/cpu/cpu.mixed.json"),
        include_str!("../../../benchmarks/database/database.cache.json"),
        include_str!("../../../benchmarks/database/database.oltp.json"),
        include_str!("../../../benchmarks/deployment/deployment.container.json"),
        include_str!("../../../benchmarks/memory/memory.bandwidth.json"),
        include_str!("../../../benchmarks/network/network.transfer.json"),
        include_str!("../../../benchmarks/storage/storage.mixed.json"),
        include_str!("../../../benchmarks/web/node.runtime.json"),
        include_str!("../../../benchmarks/web/php.runtime.json"),
        include_str!("../../../benchmarks/web/web.static.json"),
        include_str!("../../../benchmarks/wordpress/wordpress.site.json"),
    ];

    #[test]
    fn v4_replays_reservations_across_profiles_storage_sizes_and_cycle_counts() {
        use darcbench_protocol::{ModuleId, ModuleRef};
        let cases = include_str!("../../../benchmarks/memory/reservation-v4.csv");
        let catalogue: Vec<Value> = CATALOGUES
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        for line in cases.lines().skip(1) {
            let cols: Vec<_> = line.split(',').collect();
            let n = |i: usize| cols[i].parse::<u64>().unwrap();
            let mut b = io_tests::quick_bundle(fixture("memory.bandwidth"));
            b.run.modules = cols[6]
                .split_whitespace()
                .map(|id| {
                    let manifest = catalogue.iter().find(|m| m["id"] == id).unwrap();
                    ModuleRef {
                        id: ModuleId::new(id).unwrap(),
                        version: manifest["version"].as_str().unwrap().into(),
                    }
                })
                .collect();
            b.run.workload_profile = Some(cols[0].parse().unwrap());
            b.run.cycle_target_minutes = (n(2) != 0).then_some(n(2) as u32);
            let expected = n(5);
            b.modules[0].context["plan"]["evidence_reserve_bytes"] = expected.into();
            // A run may stop before storage. A subsequent successful
            // attempt binds the precise number of fixture-fill seconds.
            check_reservation(&b, None).unwrap();
            if b.run
                .modules
                .iter()
                .any(|m| m.id.as_str() == "storage.mixed")
            {
                let mut storage = fixture("storage.mixed");
                storage.context["plan"]["fixture_bytes"] = (n(1) << 20).into();
                let footprint = catalogue
                    .iter()
                    .filter(|entry| {
                        entry["id"] != "storage.mixed"
                            && b.run.modules.iter().any(|m| entry["id"] == m.id.as_str())
                    })
                    .map(|entry| entry["max_bytes_written"].as_u64().unwrap())
                    .sum::<u64>();
                // The 64 MiB planning floor cannot pass admission. Use a
                // 512 MiB fixture in the same one-second fill band here.
                let mut preview = darcbench_protocol::events::PreflightCompleted {
                    risk: darcbench_protocol::events::RiskClass::HeavyLoad,
                    passed: true,
                    findings: vec![],
                    estimated_duration_s: n(3) * n(4),
                    estimated_bytes_written: footprint + (n(1).max(512) << 20),
                    estimated_network_bytes: 0,
                    estimated_peak_memory_bytes: 16 << 30,
                    estimated_write_volume_bytes: 0,
                };
                check_reservation(&b, Some(&preview)).unwrap();
                preview.estimated_bytes_written -= 1;
                assert!(check_reservation(&b, Some(&preview)).is_err(), "{line}");
                preview.estimated_bytes_written = 0;
                assert!(check_reservation(&b, Some(&preview)).is_err(), "{line}");
                b.modules.push(storage);
                check_reservation(&b, None).unwrap();
                b.modules[1].context["plan"]["fixture_bytes"] = if n(1) == 64 {
                    json!(2048_u64 << 20)
                } else {
                    json!(64_u64 << 20)
                };
                assert!(check_reservation(&b, None).is_err(), "{line}");
                b.modules.pop();
            }
            for bad in [0, expected - 1, expected + 1, u64::MAX] {
                b.modules[0].context["plan"]["evidence_reserve_bytes"] = bad.into();
                assert!(check_reservation(&b, None).is_err(), "{line}");
            }
        }
    }

    #[test]
    fn v4_rejects_a_changed_forecast_or_budget_even_when_the_shapes_still_fit() {
        let mut b = io_tests::quick_bundle(fixture("memory.bandwidth"));
        check_bundle(&b, None).unwrap();
        let plan = &b.modules[0].context["plan"];
        let budget = plan["budget_bytes"].as_u64().unwrap();
        let reserve = plan["evidence_reserve_bytes"].as_u64().unwrap();
        for (field, value) in [
            ("budget_bytes", budget),
            ("evidence_reserve_bytes", reserve),
        ] {
            for bad in [value - 1, value + 1, 0, u64::MAX] {
                b.modules[0].context["plan"][field] = bad.into();
                assert!(check_bundle(&b, None).is_err(), "{field} {bad}");
            }
            b.modules[0].context["plan"][field] = value.into();
        }
        let mut next = b.modules[0].clone();
        next.cycle = 1;
        next.context["plan"]["evidence_reserve_bytes"] = (reserve + 1).into();
        b.modules.push(next);
        assert_eq!(check_reservation(&b, None).unwrap_err().module_index, 1);
        b.modules[1].status = ModuleStatus::Cancelled;
        check_reservation(&b, None).unwrap();
    }

    fn set_single(metric: &mut Metric, value: f64) {
        metric.samples.clear();
        metric.value = value;
        metric.summary = summarize(&[value]).unwrap();
        metric.summary.cv = None;
    }

    /// Construct a deterministic search that selects the original work
    /// counts. The synthetic timers belong only to this in-memory fixture.
    fn confirmed_fixture(id: &str) -> ModuleResult {
        let mut m = frozen_fixture(id);
        let (version, suffix) = if id == "cpu.mixed" {
            ("4.0.0", "iterations")
        } else {
            ("3.1.1", "passes")
        };
        m.module.version = version.into();
        m.context.insert("workload_version".into(), json!(version));
        m.context
            .insert("calibration_policy".into(), json!("confirm_threshold_v1"));
        let mut traces = json!({});
        for metric in &m.metrics {
            let count = m.context["calibration"][format!("{}.{suffix}", metric.key)]
                .as_u64()
                .unwrap();
            let mut n = 1_u64;
            let mut trace = vec![];
            while n * 4 < count {
                trace.push(json!({"iterations":n,"elapsed_ms":[25.0]}));
                m.duration_ms += 25.0;
                n *= 2;
            }
            let ms = 200.0 * n as f64 / count as f64;
            trace.push(json!({"iterations":n,"elapsed_ms":[ms,ms]}));
            m.duration_ms += 2.0 * ms;
            traces[&metric.key] = json!(trace);
        }
        m.context.insert("calibration_probes".into(), traces);
        m
    }

    /// The CPU baselines share the same signed evidence layout.
    pub(crate) fn cpu_fixture(version: &str) -> ModuleResult {
        let mut cpu = confirmed_fixture("cpu.mixed");
        cpu.module.version = version.into();
        cpu.context
            .insert("workload_version".into(), version.into());
        cpu
    }

    pub(crate) fn fixture(id: &str) -> ModuleResult {
        match id {
            "cpu.mixed" => return confirmed_fixture(id),
            "memory.bandwidth" => {
                let mut m = confirmed_fixture(id);
                m.module.version = "4.0.0".into();
                m.context.insert("workload_version".into(), json!("4.0.0"));
                let free = io_tests::quick_bundle(m.clone())
                    .environment
                    .memory
                    .available_bytes;
                m.context["plan"]["budget_bytes"] = json!((free - free / 16) / 4);
                m.context["plan"]["evidence_reserve_bytes"] = json!(2_981_888);
                m.context.insert("cache_domains".into(), Value::Null);
                m.context.insert("cache_review".into(), Value::Null);
                warn(&mut m, None, WarningCode::ValidationFailed);
                m.warnings.last_mut().unwrap().message = "Cache domain coverage is incomplete. The agent cannot establish the available cache capacity.".into();
                return m;
            }
            "web.static" => return io_tests::capacity_web_fixture(),
            "storage.mixed" => return io_tests::storage_v4(),
            _ => {}
        }
        let mut module = result(
            id,
            match id {
                "database.cache" => "2.0.0",
                "php.runtime" => "2.0.2",
                "node.runtime" => "4.0.1",
                _ => "1.0.1",
            },
        );
        if matches!(id, "node.runtime" | "php.runtime") {
            module
                .context
                .insert("startup_wait_method".into(), json!("pidfd_poll"));
            let limit = if id == "php.runtime" { 128 } else { 256 };
            module.context.insert(
                "resident_watch".into(),
                json!({
                    "interval_ms":50, "limit_bytes":limit << 20,
                    "observations":1, "unavailable":0,
                }),
            );
        }
        if id == "node.runtime" {
            module.context.insert("module_tree_size".into(), json!(64));
            module.context.insert(
                "module_load_check".into(),
                json!({"iterations":2,"checksum":2 * 64 * 48}),
            );
            module.context.insert("async_fileio".into(), json!({
                "payload_bytes":4096, "max_ops_per_invocation":8192, "iterations_per_rep":2,
                "calibration":[{"iterations":1,"elapsed_ms":100.0}], "planned_payload_bytes":13 * 4096
            }));
        }
        if id == "php.runtime" {
            let mut calibration = serde_json::Map::new();
            for &(key, _, _, _) in rules(id, &module.module.version).unwrap() {
                if key != "startup.cold" {
                    calibration.insert(
                        key.into(),
                        json!({
                            "iterations_per_rep":2,
                            "probes":[{"iterations":1,"elapsed_ms":[100.0,100.0]}]
                        }),
                    );
                }
            }
            module
                .context
                .insert("calibration".into(), calibration.into());
            module.context.insert("bcrypt_cost".into(), json!(8));
            module.context.insert(
                "bcrypt_check".into(),
                json!({"iterations":2,"checksum":2 * 12404}),
            );
        }
        if id == "database.cache" {
            module.context = json!({
                "clients":"50", "requests_per_command":"100000", "keyspace":"10000",
                "preloaded_keys":10000, "value_bytes":"64", "pipeline_depth":"16",
                "roundtrip_probe_samples":"471", "read_phases":{
                    "get.throughput":{"hits":100000,"misses":0,"ops_per_second":100000.0},
                    "pipelined.throughput":{"hits":100000,"misses":0,"ops_per_second":100000.0}
                }
            })
            .as_object()
            .unwrap()
            .clone()
            .into();
        }
        module
            .context
            .insert("workload_version".into(), json!(module.module.version));
        for &(key, unit, direction, kind) in rules(id, &module.module.version).unwrap() {
            let mut metric = constant(key, unit, 10.0, 200.0, true);
            metric.direction = direction;
            match kind {
                Single | Estimated(_) | Observed(_) => {
                    let value = if key == "cache.speedup" {
                        1.0
                    } else if id == "database.cache" && key.ends_with(".throughput") {
                        100_000.0
                    } else {
                        10.0
                    };
                    set_single(&mut metric, value);
                    metric.tail_quantile = matches!(kind, Estimated(_) | Observed(95 | 99));
                }
                Duration(n) => {
                    metric = constant(key, unit, 10.0, 10.0, false);
                    metric.samples.resize(n, metric.samples[0].clone());
                    for (i, s) in metric.samples.iter_mut().enumerate() {
                        s.rep = i as u32;
                    }
                    metric.summary = summarize(&vec![10.0; n]).unwrap();
                }
                Runtime if key == "startup.cold" => metric = constant(key, unit, 25.0, 200.0, true),
                Runtime => {}
                Network | Jitter => {
                    unreachable!("network uses a simulated transport in darcbench-modules")
                }
            }
            module.metrics.push(metric);
        }
        module
    }

    #[test]
    fn confirmed_search_requires_the_selected_count_and_all_probe_time() {
        for id in ["cpu.mixed", "memory.bandwidth"] {
            let mut m = confirmed_fixture(id);
            let mut ms = 0.0;
            for metric in &m.metrics {
                ms += calibration_floor_ms(&m, &metric.key, Profile::Quick).unwrap();
                ms += metric.samples.iter().map(|s| s.duration_ms).sum::<f64>();
            }
            m.duration_ms = ms;
            inspect(&m).unwrap();
            m.duration_ms -= 0.01;
            assert_eq!(inspect(&m).unwrap_err().field, "duration_ms");
            m.duration_ms += 1000.0;
            let key = &m.metrics[0].key;
            for field in [
                "first",
                "confirmation",
                "replay",
                "duration",
                "extra",
                "policy",
            ] {
                let mut bad = m.clone();
                let trace = bad.context["calibration_probes"][key]
                    .as_array_mut()
                    .unwrap();
                let last = trace.len() - 1;
                match field {
                    "first" => trace[0]["iterations"] = json!(2),
                    "confirmation" => {
                        trace[last]["elapsed_ms"].as_array_mut().unwrap().pop();
                    }
                    "replay" => trace.push(trace[last].clone()),
                    "duration" => trace[last]["elapsed_ms"] = json!([100000.0, 100000.0]),
                    "extra" => bad.context["calibration_probes"]["unknown"] = json!([]),
                    _ => bad.context["calibration_policy"] = json!("single"),
                }
                assert!(inspect(&bad).is_err(), "{id} {field}");
            }
        }
    }

    #[test]
    fn current_dispatch_requires_all_signed_runtime_flags_with_boolean_values() {
        for version in ["1.2.1", "2.0.0", "3.0.0", "4.0.0"] {
            check_cpu_dispatch(version);
        }
    }

    fn check_cpu_dispatch(version: &str) {
        let b = super::io_tests::quick_bundle(cpu_fixture(version));
        assert!(check_bundle(&b, None).unwrap().all_contracts_checked());
        for invalid in [json!(1), json!(null), json!("enabled")] {
            let mut m = b.clone();
            m.modules[0].context["isa_dispatch"]["avx2"] = invalid;
            assert_eq!(
                check_bundle(&m, None).unwrap_err().field,
                "context.isa_dispatch"
            );
        }
        let mut m = b;
        let flags = m.modules[0].context["isa_dispatch"]
            .as_object_mut()
            .unwrap();
        flags.remove("vaes");
        flags.insert("other".into(), json!(false));
        assert_eq!(
            check_bundle(&m, None).unwrap_err().field,
            "context.isa_dispatch"
        );
    }

    #[test]
    fn cpu_json_baselines_require_the_same_timing_and_calibration_evidence() {
        for version in ["1.2.1", "2.0.0", "3.0.0", "4.0.0"] {
            let cpu = cpu_fixture(version);
            assert!(inspect(&cpu).unwrap().all_contracts_checked());
            for field in ["timing", "target_rep_ms", "calibration_probes"] {
                let mut bad = cpu.clone();
                bad.context.remove(field);
                assert_eq!(
                    inspect(&bad).unwrap_err().field,
                    format!("context.{field}"),
                    "{version}"
                );
            }
            let mut bad = cpu;
            bad.context["calibration_probes"]["json_roundtrip.multi"][0]["iterations"] = json!(2);
            assert_eq!(
                inspect(&bad).unwrap_err().field,
                "context.calibration_probes",
                "{version}"
            );
        }
    }

    #[test]
    fn every_current_manifest_agrees_with_its_versioned_verification_contract() {
        let mut checked = BTreeSet::new();
        let mut total = 0;
        for text in CATALOGUES {
            let doc: Value = serde_json::from_str(text).unwrap();
            let id = doc["id"].as_str().unwrap();
            let version = doc["version"].as_str().unwrap();
            if let Some(bound) = super::primary_cv_bound(id) {
                assert_eq!(doc["stability_cv_bound"].as_f64(), Some(bound), "{id}");
            }
            assert_eq!(
                json!(comparability_keys(id, version).unwrap()),
                doc["comparability"],
                "{id}"
            );
            assert!(checked.insert(id.to_owned()));
            let mut description = vec![];
            if let Some(rules) = rules(id, version) {
                description.extend(rules.iter().map(|&(key, unit, direction, _)| {
                    (key.to_owned(), unit.to_owned(), direction)
                }));
            } else {
                let module = fixture(id);
                assert_eq!(module.module.version, version, "{id}");
                inspect(&module).unwrap();
                description.extend(
                    module
                        .metrics
                        .iter()
                        .map(|m| (m.key.clone(), m.unit.clone(), m.direction)),
                );
            }
            let keys: BTreeSet<_> = doc["metrics"]
                .as_array()
                .unwrap()
                .iter()
                .map(|k| k.as_str().unwrap())
                .collect();
            assert_eq!(keys.len(), doc["metrics"].as_array().unwrap().len());
            assert_eq!(keys.len(), description.len(), "{id}");
            assert_eq!(
                keys,
                description.iter().map(|t| t.0.as_str()).collect(),
                "{id}"
            );
            for (key, unit, dir) in description {
                let base = if matches!(id, "cpu.mixed" | "memory.bandwidth") {
                    key.split_once('.').unwrap().0
                } else {
                    &key
                };
                let work = doc["workloads"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|w| w["key"] == base)
                    .unwrap();
                assert_eq!(work["direction"], json!(dir), "{id}/{key}");
                assert_eq!(work["unit"], unit, "{id}/{key}");
                total += 1;
            }
        }
        assert_eq!(total, 91);
    }

    #[test]
    fn an_unchanged_value_cannot_justify_a_different_metric_or_an_unexplained_omission() {
        for text in CATALOGUES {
            let doc: Value = serde_json::from_str(text).unwrap();
            let id = doc["id"].as_str().unwrap();
            if id == "network.transfer" {
                continue;
            }
            let module = fixture(id);
            assert!(inspect(&module).unwrap().all_contracts_checked(), "{id}");
            for (index, metric) in module.metrics.iter().enumerate() {
                for change in [
                    "key",
                    "unit",
                    "direction",
                    "tail",
                    "dispersion",
                    "omit",
                    "repeat",
                ] {
                    let mut bad = module.clone();
                    let m = &mut bad.metrics[index];
                    match change {
                        "key" => m.key.push_str(".extra"),
                        "unit" => m.unit.push_str("/s"),
                        "direction" => {
                            m.direction = match m.direction {
                                Direction::HigherIsBetter => Direction::LowerIsBetter,
                                Direction::LowerIsBetter => Direction::HigherIsBetter,
                            }
                        }
                        "tail" => m.tail_quantile = !m.tail_quantile,
                        "dispersion" => m.measures_dispersion = !m.measures_dispersion,
                        "omit" => {
                            bad.metrics.remove(index);
                        }
                        _ => bad.metrics.push(metric.clone()),
                    }
                    assert!(inspect(&bad).is_err(), "{id}/{}: {change}", metric.key);
                }
            }
        }
    }

    fn omit(m: &mut ModuleResult, key: &str) {
        m.metrics.retain(|metric| metric.key != key);
    }

    #[test]
    fn pgbench_partial_is_signed_and_cannot_contribute_to_the_score() {
        let mut m = result("database.oltp", "2.1.0");
        m.status = ModuleStatus::Failed;
        m.error = Some("second phase stopped".into());
        let mut b = io_tests::quick_bundle(m);
        b.run.state = darcbench_protocol::RunState::Failed;
        b.run.duration_ms = 30_000;
        let model = ScoringModel::current();
        let key = crate::AgentKey::generate().unwrap();
        b.scores = model.score_run(b.run.profile, &b.modules);
        b.sign(&key).unwrap();
        let historical = crate::verify_offline(&b);
        assert_eq!(historical.recomputation_matched, Some(true));
        b.modules[0].context.insert(
            "pgbench_partial".into(),
            json!({
                "read.tps": {
                    "select_only": true, "scale": 10, "simple_protocol": true,
                    "clients": 8, "threads": 8, "max_tries": 1, "duration_s": 20,
                    "truncated": false, "scheduled": false, "max_lag_ms": null,
                    "tps": 1000.0, "latency_mean_ms": 8.0, "latency_stddev_ms": null,
                    "schedule_lag_ms": null, "transactions": 20000, "failed": 0,
                    "aborted_clients": 0
                }
            }),
        );
        assert!(b.verify_signature().is_err());
        b.sign(&key).unwrap();
        let checked = crate::verify_offline(&b);
        assert_eq!(checked.signature_valid, Some(true));
        assert_eq!(checked.recomputation_matched, Some(true));
        assert_eq!(checked.evidence.unwrap().incomplete_modules, 1);
        assert!(b.scores.categories.is_empty() && b.scores.total.is_none());
        let d = crate::performance_diagnostics(&b);
        assert!(d.metrics.is_empty());
        assert_eq!(d.interrupted_attempts.len(), 1);
        let info = &d.interrupted_attempts[0];
        assert!(info.lines()[0].contains("20000 transactions"));
        let display = crate::html::render(&b);
        assert!(display.contains("Interrupted attempts"));
        assert!(display.contains("1000.000 tx/s"));
        b.modules[0].context["pgbench_partial"]["read.tps"]["transactions"] = json!(0);
        b.sign(&key).unwrap();
        assert!(crate::interrupted_attempts(&b).is_empty());
        assert!(!crate::html::render(&b).contains("Interrupted attempts"));
    }

    #[test]
    fn degradation_must_explain_the_specific_missing_phase_and_dependents() {
        for (id, missing, related) in [
            (
                "database.cache",
                "roundtrip.unloaded_mean",
                &["roundtrip.unloaded_max"][..],
            ),
            (
                "database.oltp",
                "write.latency_mean",
                &["write.latency_estimated_p95"],
            ),
            ("database.oltp", "read.latency_estimated_p95", &[]),
            (
                "deployment.container",
                "build.uncached",
                &["build.cached", "cache.speedup"],
            ),
            (
                "deployment.container",
                "startup.cold",
                &["health.to_serving"],
            ),
            ("deployment.container", "image.load", &[]),
            ("wordpress.site", "origin.capacity", &[]),
            ("wordpress.site", "admin.dashboard", &[]),
            ("php.runtime", "array.ops", &[]),
            ("node.runtime", "module.load", &[]),
        ] {
            let mut module = fixture(id);
            omit(&mut module, missing);
            if id == "database.cache" {
                module
                    .context
                    .insert("roundtrip_probe_samples".into(), json!("0"));
            }
            for key in related {
                omit(&mut module, key);
            }
            warn(
                &mut module,
                Some("unrelated"),
                WarningCode::ValidationFailed,
            );
            warn(&mut module, Some(missing), WarningCode::HighVariance);
            assert!(inspect(&module).is_err(), "{id}/{missing}");
            warn(&mut module, Some(missing), WarningCode::ValidationFailed);
            inspect(&module).unwrap();
            module.status = ModuleStatus::Completed;
            assert!(inspect(&module).is_err());
            module.metrics.clear();
            module.status = ModuleStatus::Failed;
            inspect(&module).unwrap();
        }
    }

    #[test]
    fn a_signed_zero_cache_mean_keeps_its_score_but_loses_comparison_eligibility() {
        let mut module = fixture("database.cache");
        for (key, value) in [
            ("valkey_version", "8.1.9"),
            ("valkey_image", "valkey-fixture"),
            ("appendonly", "no"),
            ("save", "3600 1 300 100 60 10000"),
            ("io_threads", "1"),
            ("data_directory_is_tmpfs", "yes"),
        ] {
            module.context.insert(key.into(), json!(value));
        }
        let mean = "roundtrip.unloaded_mean";
        set_single(
            module.metrics.iter_mut().find(|m| m.key == mean).unwrap(),
            0.0,
        );
        set_single(
            module
                .metrics
                .iter_mut()
                .find(|m| m.key == "roundtrip.unloaded_max")
                .unwrap(),
            1.0,
        );
        let mut b = io_tests::quick_bundle(module);
        let env = b.comparison_environment();
        let missing =
            crate::bundle::attach_comparability_records(&mut b.modules, &b.meta, &env, &|id| {
                comparability_keys(id.as_str(), "2.0.0")
                    .unwrap()
                    .iter()
                    .map(|k| k.to_string())
                    .collect()
            });
        assert!(missing.is_empty(), "{missing:?}");
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        assert!(b
            .scores
            .unreferenced_metrics
            .contains(&format!("database.cache/{mean}")));
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let checked = crate::verify_offline(&b);
        assert_eq!(checked.signature_valid, Some(true));
        assert_eq!(checked.recomputation_matched, Some(true));
        let evidence = checked.evidence.unwrap();
        assert!(evidence.all_contracts_checked());
        assert_eq!(evidence.missing_comparability_records, 0);
        assert!(!evidence.comparison_facts_checked());
        assert!(checked.verdict.reasons.iter().any(
            |reason| matches!(reason, darcbench_protocol::VerdictReason::ModuleDegraded {reason,..}
                if reason.contains("timer resolution"))
        ));
        let diagnostics = crate::performance_diagnostics(&b);
        assert!(
            !diagnostics
                .metrics
                .iter()
                .find(|m| m.key.ends_with(mean))
                .unwrap()
                .consistent_series
        );
        assert!(
            diagnostics
                .metrics
                .iter()
                .find(|m| m.key.ends_with("get.throughput"))
                .unwrap()
                .consistent_series
        );
        assert!(crate::html::render(&b).contains("Valkey PING"));
    }

    fn cache_with_windows() -> ModuleResult {
        let mut m = fixture("database.cache");
        m.module.version = "2.2.0".into();
        m.duration_ms = 20_000.0;
        m.context.insert("sandbox".into(), json!({
            "engine": "podman", "version": "4.9.3",
            "limits":{"memory_bytes":1073741824,"memory_controller":"v2","pids":512,"swap_bytes":0}
        }));
        let counters = json!({
            "memory_current_bytes":2048,"memory_peak_bytes":4096,
            "memory_max_events":0,"oom_kills":0,"pids_max_events":0,
            "cpu_usage_us":null,"cpu_throttled_us":null,"cpu_throttled_periods":null,
        });
        m.context.insert(
            "service_cgroups".into(),
            json!({"valkey":{
                "before":counters,"after":counters,"interval_us":9_000_000
            }}),
        );
        let observed = |reads: u64, writes: u64, increments: u64| {
            json!({
                "hits":reads,"misses":0,"get":reads,"set":writes,"incr":increments,
                "failed":0,"rejected":0
            })
        };
        let window = |after: Value| {
            json!({
                "elapsed_ns":1_000_000_000,"reported_ops_per_second":100000.0,"after":after
            })
        };
        m.context.insert(
            "cache_trace".into(),
            json!({
                "initial":observed(10000,10000,0),
                "phases":[window(observed(110000,10000,0)),window(observed(210000,10000,0)),
                    window(observed(210000,110000,0)),window(observed(210000,110000,100000))],
                "probe":{"elapsed_ns":5_000_000_000_u64,
                    "reported":{"min_ms":0,"max_ms":2,"mean_ms":0.23,"samples":471}}
            }),
        );
        for metric in &mut m.metrics {
            let value = match metric.key.as_str() {
                "roundtrip.unloaded_mean" => 0.23,
                "roundtrip.unloaded_max" => 2.0,
                _ => 100_000.0,
            };
            set_single(metric, value);
        }
        for key in ["get.throughput", "pipelined.throughput"] {
            m.context["read_phases"][key]["ops_per_second"] = json!(100_000.0);
        }
        m
    }

    #[test]
    fn valkey_checks_server_work_and_timer_windows_even_if_summaries_agree() {
        let m = cache_with_windows();
        assert_eq!(inspect(&m).unwrap().contract_checked_modules, 1);
        for (pointer, bad) in [
            ("/initial/get", json!(20000)),
            ("/phases/2/after/set", json!(109999)),
            ("/phases/1/after/hits", json!(209999)),
            ("/phases/2/after/failed", json!(1)),
            ("/phases/3/after/rejected", json!(1)),
            ("/phases/3/after/incr", json!(100001)),
            ("/phases/3/elapsed_ns", json!(998_999_999)),
            ("/probe/elapsed_ns", json!(4_999_999_999_u64)),
            ("/probe/reported/min_ms", json!(1)),
            ("/probe/reported/samples", json!(470)),
            ("/probe/reported/max_ms", json!(3)),
            ("/probe/reported/mean_ms", json!(0.22)),
            ("/probe/reported", Value::Null),
        ] {
            let mut changed = m.clone();
            *changed.context["cache_trace"].pointer_mut(pointer).unwrap() = bad;
            assert!(inspect(&changed).is_err(), "{pointer}");
        }

        let mut short = m.clone();
        short.context["service_cgroups"]["valkey"]["interval_us"] = json!(8_999_999);
        assert!(inspect(&short).is_err());
        let mut slow = m;
        for metric in &mut slow.metrics {
            if metric.key.ends_with(".throughput") {
                set_single(metric, 10.0);
            }
        }
        for key in ["get.throughput", "pipelined.throughput"] {
            slow.context["read_phases"][key]["ops_per_second"] = json!(10.0);
        }
        for window in slow.context["cache_trace"]["phases"]
            .as_array_mut()
            .unwrap()
        {
            window["reported_ops_per_second"] = json!(10.0);
        }
        assert!(inspect(&slow).is_err());
        slow.module.version = "2.1.0".into();
        slow.context.remove("cache_trace");
        assert!(inspect(&slow).is_err());
    }

    #[test]
    fn earlier_valkey_results_must_fit_their_whole_module_and_service_clocks() {
        let mut m = cache_with_windows();
        m.module.version = "2.1.0".into();
        m.context.remove("cache_trace");
        inspect(&m).unwrap();
        let mut short = m.clone();
        short.context["service_cgroups"]["valkey"]["interval_us"] = json!(1);
        assert!(inspect(&short).is_err());
        // Permit one fractional tick at each client boundary.
        m.context["service_cgroups"]["valkey"]["interval_us"] = json!(8_996_000);
        inspect(&m).unwrap();
        m.module.version = "2.0.0".into();
        m.context.remove("service_cgroups");
        m.context.remove("sandbox");
        m.duration_ms = 8_996.0;
        inspect(&m).unwrap();
        m.duration_ms = 8_995.0;
        assert!(inspect(&m).is_err());
        m.duration_ms = 20_000.0;
        m.context.insert(
            "roundtrip_probe_samples".into(),
            json!(u64::MAX.to_string()),
        );
        assert!(inspect(&m).is_err());
    }

    #[test]
    fn valkey_preserves_zero_measurements_and_requires_the_resolution_warning() {
        let mut m = cache_with_windows();
        let key = "roundtrip.unloaded_mean";
        let metric = m.metrics.iter_mut().find(|v| v.key == key).unwrap();
        set_single(metric, 0.0);
        m.context["cache_trace"]["probe"]["reported"]["mean_ms"] = json!(0.0);
        // Two elapsed ticks in 471 samples round to 0.00 ms.
        assert!(inspect(&m).is_err());
        warn(&mut m, Some(key), WarningCode::ValidationFailed);
        inspect(&m).unwrap();
        let max = "roundtrip.unloaded_max";
        m.context["cache_trace"]["probe"]["reported"]["max_ms"] = json!(0);
        set_single(m.metrics.iter_mut().find(|v| v.key == max).unwrap(), 0.0);
        assert!(inspect(&m).is_err());
        warn(&mut m, Some(max), WarningCode::ValidationFailed);
        inspect(&m).unwrap();
    }

    #[test]
    fn valkey_reads_must_serve_the_declared_population_in_both_phases() {
        let original = fixture("database.cache");
        inspect(&original).unwrap();
        for (key, value) in [
            ("preloaded_keys", json!(9999)),
            ("keyspace", json!("9999")),
            ("clients", json!("1")),
            ("pipeline_depth", json!("1")),
            ("value_bytes", json!("1")),
            ("requests_per_command", json!("200")),
            ("roundtrip_probe_samples", json!("0")),
            ("read_phases", Value::Null),
        ] {
            let mut m = original.clone();
            m.context.insert(key.into(), value);
            assert!(inspect(&m).is_err(), "{key}");
        }
        for key in ["get.throughput", "pipelined.throughput"] {
            for (field, bad) in [
                ("hits", json!(99999)),
                ("misses", json!(1)),
                ("ops_per_second", json!(11.0)),
            ] {
                let mut m = original.clone();
                m.context.get_mut("read_phases").unwrap()[key][field] = bad;
                assert_eq!(inspect(&m).unwrap_err().field, "context.read_phases");
            }
            let mut m = original.clone();
            omit(&mut m, key);
            warn(&mut m, Some(key), WarningCode::ValidationFailed);
            assert!(inspect(&m).is_err());
        }
        let mut old = original;
        old.module.version = "1.0.1".into();
        old.context.clear();
        inspect(&old).unwrap();
    }

    #[test]
    fn paired_summaries_have_to_agree_even_if_individually_valid() {
        for (id, key, bad_value) in [
            ("database.cache", "roundtrip.unloaded_max", 9.0),
            ("database.oltp", "read.latency_estimated_p95", 9.0),
            ("deployment.container", "cache.speedup", 2.0),
        ] {
            let mut module = fixture(id);
            set_single(
                module.metrics.iter_mut().find(|m| m.key == key).unwrap(),
                bad_value,
            );
            assert!(inspect(&module).is_err());
        }
        let mut m = fixture("deployment.container");
        omit(&mut m, "cache.speedup");
        warn(&mut m, Some("cache.speedup"), WarningCode::ValidationFailed);
        assert!(inspect(&m).is_err());
        set_single(
            m.metrics
                .iter_mut()
                .find(|m| m.key == "build.cached")
                .unwrap(),
            11.0,
        );
        inspect(&m).unwrap();
    }

    #[test]
    fn deployment_v3_preserves_a_visible_regression_and_a_successful_first_build() {
        let mut m = fixture("deployment.container");
        m.module.version = "3.0.0".into();
        m.duration_ms = 60_000.0;
        m.context.insert("sandbox".into(), json!({
            "engine": "docker", "version": "29.1.3",
            "limits":{"memory_bytes":1073741824,"memory_controller":"v2","pids":512,"swap_bytes":0}
        }));
        inspect(&m).unwrap();
        set_single(
            m.metrics
                .iter_mut()
                .find(|m| m.key == "build.cached")
                .unwrap(),
            11.0,
        );
        assert!(inspect(&m).is_err());
        set_single(
            m.metrics
                .iter_mut()
                .find(|m| m.key == "cache.speedup")
                .unwrap(),
            10.0 / 11.0,
        );
        inspect(&m).unwrap();
        omit(&mut m, "cache.speedup");
        warn(&mut m, Some("cache.speedup"), WarningCode::ValidationFailed);
        assert!(inspect(&m).is_err());
        omit(&mut m, "build.cached");
        assert!(inspect(&m).is_err());
        warn(&mut m, Some("build.cached"), WarningCode::ValidationFailed);
        inspect(&m).unwrap();
        omit(&mut m, "build.uncached");
        warn(
            &mut m,
            Some("build.uncached"),
            WarningCode::ValidationFailed,
        );
        // An export with no successful build is an impossible record.
        assert!(inspect(&m).is_err());
    }

    #[test]
    fn service_dispersion_is_checked_even_when_the_median_is_unchanged() {
        for (id, key) in [
            ("deployment.container", "health.to_serving"),
            ("wordpress.site", "origin.warm"),
            ("php.runtime", "startup.cold"),
            ("node.runtime", "startup.cold"),
        ] {
            let mut m = fixture(id);
            let metric = m.metrics.iter_mut().find(|k| k.key == key).unwrap();
            let n = metric.summary.n;
            let mut values = Vec::new();
            for (i, sample) in metric.samples.iter_mut().filter(|s| !s.warmup).enumerate() {
                let middle = n / 2;
                let multiplier = match i.cmp(&middle) {
                    std::cmp::Ordering::Less => 0.7,
                    std::cmp::Ordering::Equal => 1.0,
                    std::cmp::Ordering::Greater => 1.3,
                };
                sample.value *= multiplier;
                sample.duration_ms *= multiplier;
                values.push(sample.value);
            }
            metric.summary = summarize(&values).unwrap();
            assert!(metric.summary.is_unstable(0.20), "{id}");
            assert_eq!(inspect(&m).unwrap_err().field, "warnings", "{id}");
            warn(&mut m, Some(key), WarningCode::HighVariance);
            inspect(&m).unwrap();
        }
    }

    #[test]
    fn a_partial_duration_series_reports_the_loss_and_preserves_rep_numbers() {
        for (id, key) in [
            ("wordpress.site", "origin.warm"),
            ("deployment.container", "health.to_serving"),
        ] {
            let mut m = fixture(id);
            let index = m.metrics.iter().position(|v| v.key == key).unwrap();
            while m.metrics[index].samples.len() > 1 {
                let metric = &mut m.metrics[index];
                metric.samples.pop();
                let n = metric.samples.len();
                metric.summary = summarize(&vec![10.0; n]).unwrap();
                let needed = if id == "wordpress.site" { 5 } else { 3 };
                assert!(inspect(&m).is_err());
                let mut degraded = m.clone();
                warn(&mut degraded, Some(key), WarningCode::ValidationFailed);
                assert_eq!(inspect(&degraded).is_ok(), n >= needed);
                degraded.metrics[index].samples[0].duration_ms += 1.0;
                assert!(inspect(&degraded).is_err());
            }
        }
    }

    #[test]
    fn only_archived_workloads_may_use_the_approximate_interval_or_omit_mad() {
        let mut module = fixture("php.runtime");
        let values: Vec<_> = (101..=111).map(f64::from).collect();
        for metric in &mut module.metrics {
            metric.samples = (0usize..14)
                .map(|i| {
                    let value = values[i.saturating_sub(3usize)];
                    darcbench_protocol::MetricSample {
                        warmup: i < 3,
                        rep: if i < 3 { i } else { i - 3 } as u32,
                        value,
                        duration_ms: if metric.key == "startup.cold" {
                            value * 8.0
                        } else {
                            100_000.0 / value
                        },
                    }
                })
                .collect();
            metric.summary = summarize(&values).unwrap();
            metric.value = metric.summary.median;
        }
        module.duration_ms = 120_000.0;
        for trace in module
            .context
            .get_mut("calibration")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            *trace = json!({
                "iterations_per_rep": 100,
                "probes": [
                    {"iterations": 1, "elapsed_ms": [5.0]},
                    {"iterations": 16, "elapsed_ms": [80.0]},
                    {"iterations": 32, "elapsed_ms": [160.0, 160.0]}
                ]
            });
        }
        module.context.insert(
            "bcrypt_check".into(),
            json!({"iterations":100,"checksum":100 * 12404}),
        );
        let replay = |m: &ModuleResult, workload| {
            super::check(std::slice::from_ref(m), None, Profile::Deep, workload, None)
        };
        let current = Some(Profile::Deep);
        replay(&module, current).unwrap();
        assert_eq!(module.metrics[0].summary.ci95, Some((102.0, 110.0)));
        for missing_mad in [false, true] {
            let mut m = module.clone();
            if missing_mad {
                m.metrics[0].summary.mad = None;
            } else {
                m.metrics[0].summary.ci95 = Some((103.0, 109.0));
            }
            for workload in [None, current] {
                assert_eq!(replay(&m, workload).unwrap_err().field, "summary");
            }
            m.module.version = "1.0.0".into();
            m.context.insert("workload_version".into(), json!("1.0.0"));
            assert_eq!(replay(&m, current).unwrap_err().field, "summary");
            replay(&m, None).unwrap();
            m.module.id = darcbench_protocol::ModuleId::new("future.example").unwrap();
            assert_eq!(replay(&m, None).unwrap_err().field, "summary");
        }
    }

    #[test]
    fn bcrypt_evidence_is_mandatory_from_php_1_0_2() {
        let mut module = fixture("php.runtime");
        module.module.version = "1.0.2".into();
        module
            .context
            .insert("workload_version".into(), json!("1.0.2"));
        module.context.remove("calibration");
        inspect(&module).unwrap();
        let mut check = module.context.remove("bcrypt_check").unwrap();
        assert_eq!(inspect(&module).unwrap_err().field, "samples");
        module.module.version = "1.0.1".into();
        module
            .context
            .insert("workload_version".into(), json!("1.0.1"));
        inspect(&module).unwrap();
        module.context.insert("bcrypt_cost".into(), json!(9));
        assert_eq!(inspect(&module).unwrap_err().field, "samples");
        module.context.insert("bcrypt_cost".into(), json!(8));
        module.context.insert("bcrypt_check".into(), check.clone());
        inspect(&module).unwrap();
        check["checksum"] = json!(0);
        module.context.insert("bcrypt_check".into(), check);
        assert_eq!(inspect(&module).unwrap_err().field, "samples");
    }

    #[test]
    fn stable_but_incorrect_interpreter_work_is_not_evidence() {
        for (id, versions, property, check) in [
            (
                "php.runtime",
                &["1.0.1", "1.0.2", "1.1.0", "2.0.0", "2.0.1", "2.0.2"][..],
                "bcrypt_cost",
                "bcrypt_check",
            ),
            (
                "node.runtime",
                &["2.0.0", "3.0.0", "3.0.1", "4.0.0", "4.0.1"][..],
                "module_tree_size",
                "module_load_check",
            ),
        ] {
            for &version in versions {
                let mut m = fixture(id);
                m.module.version = version.into();
                m.context.insert("workload_version".into(), json!(version));
                inspect(&m).unwrap();
                for field in ["iterations", "checksum"] {
                    let mut wrong = m.clone();
                    wrong.context.get_mut(check).unwrap()[field] = json!(1);
                    assert_eq!(inspect(&wrong).unwrap_err().field, "samples");
                }
                m.context.insert(property.into(), json!(7));
                assert!(inspect(&m).is_err());
            }
        }
    }

    #[test]
    fn php_trace_replays_all_timers_and_batch_boundaries() {
        let mut module = fixture("php.runtime");
        let trace = json!({"iterations_per_rep":2, "probes":[
            {"iterations":1,"elapsed_ms":[1000.0,20.0,25.0]},
            {"iterations":2,"elapsed_ms":[200.0,200.0]}
        ]});
        module.context.get_mut("calibration").unwrap()["json.encode"] = trace.clone();
        inspect(&module).unwrap();
        for (pointer, invalid) in [
            ("/iterations_per_rep", json!(3)),
            ("/probes/0/iterations", json!(2)),
            ("/probes/1/iterations", json!(3)),
            ("/probes/0/elapsed_ms", json!([1000.0])),
            ("/probes/0/elapsed_ms", json!([1000.0, 20.0])),
            ("/probes/0/elapsed_ms", json!([1000.0, 20.0, 0.0])),
            ("/probes/0/elapsed_ms", json!([20.0, 20.0, 25.0])),
            ("/probes/1/elapsed_ms", json!([200.0, 200.0, 200.0])),
            ("/probes/1/elapsed_ms", json!([100.0, 100.0])),
            ("/probes/1/elapsed_ms", json!([201.0, 100.0])),
            ("/probes/1/elapsed_ms", json!([1000.0, 200.0, 200.0, 200.0])),
        ] {
            let mut bad = module.clone();
            *bad.context.get_mut("calibration").unwrap()["json.encode"]
                .pointer_mut(pointer)
                .unwrap() = invalid;
            assert_eq!(
                inspect(&bad).unwrap_err().field,
                "context.calibration",
                "{pointer}"
            );
        }
        let mut short = module.clone();
        short.duration_ms = 9_000.0;
        assert_eq!(inspect(&short).unwrap_err().field, "context.calibration");
        let mut missing = module.clone();
        missing
            .context
            .get_mut("calibration")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("array.ops");
        assert_eq!(inspect(&missing).unwrap_err().field, "context.calibration");
    }

    #[test]
    fn runtime_versions_share_one_measurement_contract() {
        for (id, before, after) in [
            ("php.runtime", "2.0.0", "2.0.1"),
            ("php.runtime", "2.0.1", "2.0.2"),
            ("node.runtime", "3.0.0", "3.0.1"),
            ("node.runtime", "3.0.1", "4.0.0"),
            ("node.runtime", "4.0.0", "4.0.1"),
        ] {
            assert!(comparability_keys(id, after).is_some());
            assert_eq!(
                comparability_keys(id, after),
                comparability_keys(id, before)
            );
            for version in [before, after] {
                let mut m = fixture(id);
                if version != m.module.version {
                    m.context.remove("resident_watch");
                }
                m.module.version = version.into();
                m.context.insert("workload_version".into(), json!(version));
                inspect(&m).unwrap();
                m.context.remove("startup_wait_method");
                assert_eq!(
                    inspect(&m).unwrap_err().field,
                    "context.startup_wait_method"
                );
            }
        }
    }

    #[test]
    fn runtime_resident_checks_distinguish_absence_from_impossible_counts() {
        for id in ["php.runtime", "node.runtime"] {
            let mut m = fixture(id);
            let key = "resident_watch";
            inspect(&m).unwrap();
            m.context[key]["observations"] = json!(0);
            inspect(&m).unwrap();
            m.context[key]["unavailable"] = json!(1);
            inspect(&m).unwrap();
            for (field, value) in [
                ("limit_bytes", json!(1)),
                ("interval_ms", json!(51)),
                ("unavailable", json!(-1)),
                ("observations", json!("0")),
                ("observations", json!(u64::MAX)),
                ("observations", json!((m.duration_ms / 50.0).floor() as u64)),
                ("pid", json!(1)),
            ] {
                let mut bad = m.clone();
                bad.context[key][field] = value;
                assert_eq!(inspect(&bad).unwrap_err().field, "context.resident_watch");
            }
            m.context.remove(key);
            assert_eq!(inspect(&m).unwrap_err().field, "context.resident_watch");
        }
    }

    #[test]
    fn a_patch_version_is_read_like_the_one_before() {
        for (id, before, after, next) in [
            ("network.transfer", "4.0.0", "4.0.1", "4.0.2"),
            ("web.static", "2.1.1", "2.1.2", "2.1.3"),
            ("php.runtime", "2.0.1", "2.0.2", "2.0.3"),
            ("node.runtime", "4.0.0", "4.0.1", "4.0.2"),
        ] {
            let keys = |version| comparability_keys(id, version);
            assert!(keys(after).is_some());
            assert_eq!(keys(after), keys(before));
            // An unlisted version is reported as unknown, never verified by guess.
            assert_eq!(keys(next), None);
            assert!(rules(id, next).is_none());
        }
        let names = |version| {
            let rules = rules("network.transfer", version).unwrap();
            rules.iter().map(|rule| rule.0).collect::<Vec<_>>()
        };
        assert_eq!(names("4.0.1"), names("4.0.0"));
        assert!(rules("network.transfer", "4.0.2").is_none());
    }

    #[test]
    fn cold_start_wait_is_versioned_and_mixing_methods_requires_a_warning() {
        for (id, previous) in [("php.runtime", "1.1.0"), ("node.runtime", "2.0.0")] {
            let mut m = fixture(id);
            inspect(&m).unwrap();
            let key = "startup_wait_method";
            m.context.insert(key.into(), json!("waitid_250us"));
            inspect(&m).unwrap();
            for invalid in ["mixed", "unobserved", "unknown"] {
                m.context.insert(key.into(), json!(invalid));
                assert_eq!(
                    inspect(&m).unwrap_err().field,
                    "context.startup_wait_method"
                );
            }
            let mut mixed = m.clone();
            mixed.context.insert(key.into(), json!("mixed"));
            warn(
                &mut mixed,
                Some("startup.cold"),
                WarningCode::ValidationFailed,
            );
            inspect(&mixed).unwrap();
            m.context.remove(key);
            assert!(inspect(&m).is_err());
            m.module.version = previous.into();
            m.context.insert("workload_version".into(), json!(previous));
            inspect(&m).unwrap();
        }
    }

    #[test]
    fn node_file_budget_checks_probes_cap_and_warmup_payload() {
        let mut m = fixture("node.runtime");
        inspect(&m).unwrap();
        let mut impossible = m.clone();
        impossible.duration_ms = 8499.0;
        assert_eq!(
            inspect(&impossible).unwrap_err().field,
            "context.async_fileio"
        );
        impossible.duration_ms = 8500.0;
        inspect(&impossible).unwrap();
        for (pointer, value) in [
            ("/payload_bytes", json!(4095)),
            ("/max_ops_per_invocation", json!(8193)),
            ("/iterations_per_rep", json!(8193)),
            ("/planned_payload_bytes", json!(11 * 4096)),
            ("/calibration/0/iterations", json!(2)),
            ("/calibration/0/elapsed_ms", json!(25.0)),
            ("/calibration/0/elapsed_ms", json!(75.0)),
            ("/calibration", json!([])),
            (
                "/calibration",
                json!([{"iterations":1,"elapsed_ms":100},{"iterations":2,"elapsed_ms":100}]),
            ),
        ] {
            let mut bad = m.clone();
            *bad.context
                .get_mut("async_fileio")
                .unwrap()
                .pointer_mut(pointer)
                .unwrap() = value;
            assert_eq!(inspect(&bad).unwrap_err().field, "context.async_fileio");
        }
        let plan = m.context.get_mut("async_fileio").unwrap();
        plan["calibration"] =
            json!([1, 16, 256, 4096, 8192].map(|n| json!({"iterations":n,"elapsed_ms":1.0})));
        plan["iterations_per_rep"] = json!(8192);
        plan["planned_payload_bytes"] = json!((1 + 16 + 256 + 4096 + 8192 + 6 * 8192) * 4096);
        assert!(
            inspect(&m).is_err(),
            "payload must correspond to the samples"
        );
        let metric = m
            .metrics
            .iter_mut()
            .find(|m| m.key == "async.fileio")
            .unwrap();
        for sample in &mut metric.samples {
            sample.value = 40_960.0;
        }
        metric.value = 40_960.0;
        metric.summary = summarize(&[40_960.; 5]).unwrap();
        inspect(&m).unwrap();
    }

    #[test]
    fn runtime_attempts_preserve_work_counts_batches_and_failed_measurements() {
        for id in ["node.runtime", "php.runtime"] {
            let mut m = fixture(id);
            for i in 0..m.metrics.len() {
                let mut bad = m.clone();
                bad.metrics[i].samples[1].duration_ms += 100.0;
                assert!(inspect(&bad).is_err());
                let mut bad = m.clone();
                bad.metrics[i].samples[0].rep = 1;
                assert!(inspect(&bad).is_err());
            }
            let key = m.metrics[0].key.clone();
            m.metrics[0].samples[1].value = 0.0;
            m.metrics[0].summary = summarize(&[10.0; 4]).unwrap();
            assert!(inspect(&m).is_err());
            warn(&mut m, Some(&key), WarningCode::ValidationFailed);
            inspect(&m).unwrap();
            m.metrics[0].samples.remove(1);
            assert!(inspect(&m).is_err());
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
pub(crate) mod io_tests {
    use super::*;
    use darcbench_protocol::{
        metrics::{Warning, WarningCode},
        stats::summarize,
        Direction, MetricSample, ModuleId, ModuleRef,
    };
    use serde_json::{json, Value};

    pub(super) fn inspect(module: &ModuleResult) -> Result<EvidenceCounts, InconsistentMetric> {
        check(
            std::slice::from_ref(module),
            None,
            Profile::Quick,
            None,
            None,
        )
    }

    pub(crate) fn quick_bundle(module: ModuleResult) -> crate::Bundle {
        let mut b: crate::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        b.run.profile = Profile::Custom;
        b.run.workload_profile = Some(Profile::Quick);
        b.run.environment_digest = b.environment.performance_digest();
        b.run.modules = vec![module.module.clone()];
        b.modules = vec![module];
        b.telemetry = crate::TelemetrySummary::from_samples(&[]);
        b.signature = None;
        b
    }

    pub(crate) fn endurance_bundle(cycles: u32) -> crate::Bundle {
        let mut b = quick_bundle(storage_fixture(100));
        b.run.workload_profile = Some(Profile::Endurance);
        b.run.cycle_target_minutes = Some(if cycles > 2 { 3 } else { 2 });
        b.modules.push(super::tests::quick_fixture("cpu.mixed"));
        b.modules
            .push(super::tests::quick_fixture("memory.bandwidth"));
        let pass = std::mem::take(&mut b.modules);
        b.run.modules = pass.iter().map(|m| m.module.clone()).collect();
        for cycle in 0..cycles {
            b.telemetry.cycle_windows.push(crate::bundle::CycleWindow {
                cycle,
                start: 0,
                end: 0,
            });
            for mut m in pass.iter().cloned() {
                m.cycle = cycle;
                b.modules.push(m);
            }
        }
        if let Some(storage) = b.modules.first_mut() {
            storage.context.get_mut("plan").unwrap()["direct_io"] = json!(false);
            warn(storage, None, WarningCode::ValidationFailed);
        }
        b.run.duration_ms = b.modules.iter().map(|m| m.duration_ms.ceil() as u64).sum();
        b
    }

    #[test]
    fn a_complete_single_pass_must_report_some_work_even_on_a_custom_plan() {
        use darcbench_protocol::RunState;
        let mut m = quantile_fixture(100);
        m.status = ModuleStatus::Failed;
        m.error = Some("fixture could not be created".into());
        m.metrics.clear();
        m.context.clear();
        m.warnings.clear();
        let mut b = quick_bundle(m);
        assert_eq!(b.run.state, RunState::Completed);
        assert_eq!(check_plan(&b).unwrap_err().field, "run.modules");
        b.run.state = RunState::Failed;
        check_bundle(&b, None).unwrap();
        let cpu = super::tests::quick_fixture("cpu.mixed");
        b.run.modules.push(cpu.module.clone());
        b.modules.push(cpu);
        b.run.state = RunState::Completed;
        check_bundle(&b, None).unwrap();
    }

    #[test]
    fn endurance_completion_requires_a_reachable_target() {
        use darcbench_protocol::RunState;
        let mut b = endurance_bundle(2);
        for m in &mut b.modules {
            m.duration_ms = 10_000.0;
        }
        // With two passes, a target of 120 s requires more than 80 s of
        // cycling. A recorded 80,000 ms can include a fractional ms.
        b.run.duration_ms = 80_000;
        check_plan(&b).unwrap();
        b.run.duration_ms = 79_999;
        assert_eq!(check_plan(&b).unwrap_err().field, "run.duration_ms");
        for state in [RunState::Cancelled, RunState::Failed] {
            b.run.state = state;
            check_plan(&b).unwrap();
        }
        b.run.state = RunState::Completed;
        // Spending the announced writes ends a run before its target. Only
        // that exact reason counts, and only for a plan that writes.
        for (reason, storage, accepted) in [
            (crate::bundle::WRITE_ALLOWANCE_SPENT, true, true),
            (crate::bundle::WRITE_ALLOWANCE_SPENT, false, false),
            ("The operator had seen enough.", true, false),
        ] {
            let mut early = b.clone();
            early.run.stopped_because = Some(reason.into());
            if !storage {
                let writes = |id: &darcbench_protocol::ModuleId| id.as_str() == "storage.mixed";
                early.run.modules.retain(|m| !writes(&m.id));
                early.modules.retain(|m| !writes(&m.module.id));
            }
            let field = check_plan(&early).err().map(|error| error.field);
            assert_eq!(field, (!accepted).then_some("run.duration_ms"), "{reason}");
        }
        b.run.duration_ms = u64::MAX;
        check_plan(&b).unwrap();
        let mut three = endurance_bundle(3);
        three.run.cycle_target_minutes = Some(2);
        assert_eq!(check_plan(&three).unwrap_err().module_index, 6);
        for m in &mut three.modules {
            m.duration_ms = 1.0;
        }
        three.run.duration_ms = 89_999;
        assert!(check_plan(&three).is_err());
        three.run.duration_ms = 90_000;
        check_plan(&three).unwrap();
    }

    #[test]
    fn only_cancellation_at_dispatch_can_open_one_unattempted_cycle() {
        use darcbench_protocol::RunState;
        let mut b = endurance_bundle(3);
        b.run.state = RunState::Cancelled;
        b.modules.truncate(6);
        check_plan(&b).unwrap();

        let rejected = |b: &crate::Bundle| {
            assert_eq!(check_plan(b).unwrap_err().field, "telemetry");
        };
        let mut no_progress = b.clone();
        for m in &mut no_progress.modules[3..] {
            m.status = ModuleStatus::Failed;
            m.metrics.clear();
            m.error = Some("no result".into());
        }
        rejected(&no_progress);
        b.run.state = RunState::Failed;
        rejected(&b);
        b.run.state = RunState::Cancelled;
        let mut partial = b.clone();
        partial.modules.pop();
        rejected(&partial);
        partial.telemetry.cycle_windows.pop();
        check_plan(&partial).unwrap();
        partial.telemetry.cycle_windows.pop();
        rejected(&partial);
        b.modules.truncate(3);
        rejected(&b);
        b.modules.clear();
        rejected(&b);
        b.telemetry.cycle_windows.truncate(1);
        check_plan(&b).unwrap();
        b.telemetry.cycle_windows.clear();
        check_plan(&b).unwrap();
    }

    #[test]
    fn an_empty_pass_stops_endurance_even_after_a_successful_pass() {
        let mut b = endurance_bundle(2);
        for m in &mut b.modules[3..] {
            m.status = ModuleStatus::Failed;
            m.error = Some("Unavailable".into());
            m.metrics.clear();
        }
        assert_eq!(check_plan(&b).unwrap_err().module_index, 3);
        b.run.state = darcbench_protocol::RunState::Failed;
        check_plan(&b).unwrap();
        b.modules.rotate_left(3);
        for (i, m) in b.modules.iter_mut().enumerate() {
            m.cycle = (i / 3) as u32;
        }
        assert_eq!(check_plan(&b).unwrap_err().module_index, 0);
    }

    #[test]
    fn sequential_attempts_must_fit_the_signed_clock_including_failures() {
        let mut b = endurance_bundle(2);
        let total: f64 = b.modules.iter().map(|m| m.duration_ms).sum();
        b.run.duration_ms = total.floor() as u64;
        check_plan(&b).unwrap();
        b.run.duration_ms -= 2;
        assert_eq!(check_plan(&b).unwrap_err().field, "run.duration_ms");
        b.run.state = darcbench_protocol::RunState::Cancelled;
        b.modules.last_mut().unwrap().status = ModuleStatus::Cancelled;
        assert_eq!(check_plan(&b).unwrap_err().field, "run.duration_ms");
        b.run.duration_ms = total.ceil() as u64;
        for value in [-0.001, f64::NAN, f64::INFINITY] {
            b.modules[1].duration_ms = value;
            let failure = check_plan(&b).unwrap_err();
            assert_eq!((failure.module_index, failure.field), (1, "duration_ms"));
        }
    }

    fn rejected_after_signing(module: ModuleResult, field: &str) {
        let mut b = quick_bundle(module);
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let outcome = crate::verify_offline(&b);
        assert_eq!(outcome.signature_valid, Some(true));
        assert_eq!(outcome.recomputation_matched, Some(false));
        assert_eq!(outcome.evidence.unwrap_err().field, field);
    }

    pub(super) fn result(id: &str, version: &str) -> ModuleResult {
        ModuleResult {
            module: ModuleRef {
                id: ModuleId::new(id).unwrap(),
                version: version.into(),
            },
            status: ModuleStatus::Completed,
            cycle: 0,
            started_at: "2026-12-15T00:00:00Z".parse().unwrap(),
            finished_at: "2026-12-15T00:00:20Z".parse().unwrap(),
            duration_ms: 20_000.0,
            context: Default::default(),
            warnings: vec![],
            metrics: vec![],
            error: None,
        }
    }

    pub(super) fn warn(m: &mut ModuleResult, key: Option<&str>, code: WarningCode) {
        m.status = ModuleStatus::Degraded;
        m.warnings.push(Warning {
            code,
            metric_key: key.map(str::to_owned),
            message: String::new(),
        });
    }

    pub(super) fn constant(
        key: &str,
        unit: &str,
        value: f64,
        duration_ms: f64,
        warmup: bool,
    ) -> Metric {
        let samples = (0..5 + u32::from(warmup))
            .map(|index| MetricSample {
                rep: index.saturating_sub(u32::from(warmup)),
                warmup: warmup && index == 0,
                duration_ms,
                value,
            })
            .collect();
        Metric {
            key: key.into(),
            unit: unit.into(),
            value,
            label: key.into(),
            direction: if unit == "ms" {
                Direction::LowerIsBetter
            } else {
                Direction::HigherIsBetter
            },
            samples,
            outliers: vec![],
            summary: summarize(&[value; 5]).unwrap(),
            measures_dispersion: false,
            tail_quantile: key.ends_with("p99"),
        }
    }

    pub(super) fn web_fixture() -> ModuleResult {
        let mut m = result("web.static", "2.0.0");
        let mut capacity = json!({});
        for (key, unit, value) in [
            ("requests.small_keepalive", "req/s", 4000.0),
            ("connections.plaintext", "conn/s", 4000.0),
            ("connections.tls", "conn/s", 4000.0),
            ("throughput.medium", "MiB/s", 250.0),
            ("throughput.large", "MiB/s", 4000.0),
        ] {
            m.metrics.push(constant(key, unit, value, 501.0, true));
            capacity[key] = Value::Array(
                (0u32..6)
                    .map(|i| {
                        json!({
                            "rep":i.saturating_sub(1), "warmup":i==0, "completed":2000,
                            "errors":0, "seconds":0.5, "duration_ms":501.0,
                        })
                    })
                    .collect(),
            );
        }
        for key in ["latency.small_mean", "latency.small_p99"] {
            m.metrics.push(constant(key, "ms", 1.0, 320.0, true));
        }
        let attempts: Vec<_> = (0u32..6)
            .map(|i| {
                json!({
                    "rep":i.saturating_sub(1), "warmup":i==0, "duration_ms":320.0,
                    "scheduled":150, "completed":150, "errors":0, "saturated":false,
                    "slip_mean_ms":0.1, "worker_starvation":0, "slip_p99_ms":0.1,
                    "response_sum_ms":150.0, "response_p99_ms":1.0, "p99_less":0, "p99_equal":150,
                    "achieved_rate_per_s":500.0, "process_cpu_pct":135.0,
                })
            })
            .collect();
        m.context = json!({
            "workload_version":"2.0.0", "connections":4, "object_sizes":[1024,65536,1048576],
            "scope":"in_process_loopback", "protocol":"HTTP/1.1", "measured_reps":5,
            "tls_resumption":false,
            "latency_load_share_target":0.25, "latency_load_share":0.125, "latency_offered_rate_per_s":500.0,
            "capacity_attempts":capacity, "latency_attempts":attempts,
            "latency_probes":[
                {"offered_rate_per_s":1000.0, "scheduled":300, "completed":300, "errors":0,
                  "worker_starvation":16, "slip_mean_ms":0.2, "saturated":true},
                {"offered_rate_per_s":500.0, "scheduled":150, "completed":150, "errors":0,
                 "worker_starvation":0, "slip_mean_ms":0.1, "saturated":false}
            ],
        }).as_object().unwrap().clone().into();
        m
    }

    #[test]
    fn signed_comparison_facts_must_match_sources_and_cover_the_exact_contract() {
        use crate::bundle::{attach_comparability_records, COMPARABILITY_CONTEXT_KEY};
        let mut b = quick_bundle(web_fixture());
        let env = b.comparison_environment();
        let keys = super::comparability_keys("web.static", "2.0.0").unwrap();
        let attach = |b: &mut crate::Bundle, keys: &[&str]| {
            b.modules[0].context.remove(COMPARABILITY_CONTEXT_KEY);
            let missing = attach_comparability_records(&mut b.modules, &b.meta, &env, &|_| {
                keys.iter().map(|&k| k.to_owned()).collect()
            });
            assert!(missing.is_empty());
        };
        let verify = |b: &mut crate::Bundle| {
            b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
            b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
            let outcome = crate::verify_offline(b);
            assert_eq!(outcome.signature_valid, Some(true));
            outcome.evidence
        };
        assert_eq!(verify(&mut b).unwrap().missing_comparability_records, 1);
        attach(&mut b, &["module.version"]);
        assert!(!verify(&mut b).unwrap().comparison_facts_checked());
        attach(&mut b, keys);
        assert!(verify(&mut b).unwrap().comparison_facts_checked());
        let mut bad = b.clone();
        bad.run.environment_digest = "sha256:invented".into();
        assert_eq!(
            verify(&mut bad).unwrap_err().field,
            "run.environment_digest"
        );
        let mut bad = b.clone();
        bad.meta.build_target.push_str("-other");
        assert_eq!(
            verify(&mut bad).unwrap_err().field,
            "context.darcbench.comparability"
        );
        // A self-consistent hash of a stale fact is still false.
        b.modules[0].context.insert("connections".into(), json!(8));
        assert!(crate::bundle::verified_comparability_record(&b.modules[0]).is_ok());
        assert_eq!(
            verify(&mut b).unwrap_err().field,
            "context.darcbench.comparability"
        );
    }

    #[test]
    fn legacy_storage_fingerprints_cannot_identify_the_tested_disk() {
        let mut b = quick_bundle(quantile_fixture(100));
        let env = b.comparison_environment();
        let missing =
            crate::bundle::attach_comparability_records(&mut b.modules, &b.meta, &env, &|_| {
                comparability_keys("storage.mixed", "3.1.1")
                    .unwrap()
                    .iter()
                    .map(|key| key.to_string())
                    .collect()
            });
        assert!(missing.is_empty());
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let checked = crate::verify_offline(&b);
        assert_eq!(checked.signature_valid, Some(true));
        assert_eq!(checked.recomputation_matched, Some(true));
        let evidence = checked.evidence.unwrap();
        assert!(evidence.all_contracts_checked());
        assert_eq!(evidence.missing_comparability_records, 0);
        assert!(!evidence.comparison_facts_checked());
        assert!(comparison_coverage(&b)
            .unwrap()
            .incomplete
            .contains("storage.mixed"));
    }

    pub(crate) fn bound_storage(n: u64) -> ModuleResult {
        bound_storage_at(n, "3.1.2")
    }

    pub(super) fn bound_storage_at(n: u64, version: &str) -> ModuleResult {
        let mut m = quantile_fixture(n);
        m.module.version = version.into();
        m.context.insert("workload_version".into(), json!(version));
        // Both NVMe namespaces in the fixture inventory have the same size.
        m.context.insert(
            "scratch_mount".into(),
            json!({
                "filesystem":"ext4", "mount_options":["relatime","rw"], "super_options":["rw"],
                "device":{"name":"nvme0n1", "disk_bytes":960197124096_u64, "partition":null,
                          "start_bytes":0, "size_bytes":960197124096_u64}
            }),
        );
        m
    }

    pub(crate) fn comparable_cycles() -> crate::Bundle {
        let mut b = endurance_bundle(4);
        b.modules
            .retain(|m| m.module.id.as_str() != "memory.bandwidth");
        b.run
            .modules
            .retain(|m| m.id.as_str() != "memory.bandwidth");
        let disk = bound_storage(100);
        b.run.modules[0] = disk.module.clone();
        for m in b.modules.iter_mut().step_by(2) {
            let cycle = m.cycle;
            *m = disk.clone();
            m.cycle = cycle;
        }
        let cpu = &mut b.environment.cpu;
        cpu.affinity_cpu_ids = Some((0..cpu.logical_cpus).collect());
        cpu.affinity_cpu_count = Some(cpu.logical_cpus);
        b.run.environment_digest = b.environment.performance_digest();
        bind_cycles(&mut b);
        b
    }

    mod storage_v4;
    pub(crate) use storage_v4::storage_v4;

    fn storage_counts(read: u64, write: u64, version: &str) -> ModuleResult {
        // Keep the write budget intact. Replace only the read shape.
        let mut m = bound_storage_at(write, version);
        let other = bound_storage_at(read, version);
        let primary = "random_read_4k.qd1";
        let tail = "latency_read_4k.p99";
        for (field, key) in [
            ("io_counts", primary),
            ("calibration", "random_read_4k.qd1.operations"),
        ] {
            m.context.get_mut(field).unwrap()[key] = other.context[field][key].clone();
        }
        m.metrics.retain(|p| p.key != primary && p.key != tail);
        m.metrics.extend(
            other
                .metrics
                .into_iter()
                .filter(|p| p.key == primary || p.key == tail),
        );
        m.warnings.retain(|w| w.metric_key.as_deref() != Some(tail));
        if read < 100 {
            warn(&mut m, Some(tail), WarningCode::ValidationFailed);
        }
        m
    }

    fn one_short_storage_tail(read: bool) -> ModuleResult {
        let (reads, writes) = if read { (99, 100) } else { (100, 99) };
        storage_counts(reads, writes, "3.1.2")
    }

    #[test]
    fn quick_storage_replays_the_95_operation_case_without_inventing_tail_coverage() {
        let key = crate::AgentKey::generate().unwrap();
        for (reads, writes) in [(95, 100), (100, 95), (95, 95), (99, 100), (100, 100)] {
            let mut b = quick_bundle(storage_counts(reads, writes, "3.1.3"));
            bind_cycles(&mut b);
            b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
            b.sign(&key).unwrap();
            let verified = crate::verify_offline(&b);
            assert_eq!(verified.signature_valid, Some(true));
            assert_eq!(verified.recomputation_matched, Some(true));
            let counts = verified.evidence.unwrap();
            let missing = usize::from(reads < 100) + usize::from(writes < 100);
            assert_eq!(counts.sampled_metrics, 10 - missing);
            assert_eq!(counts.undersampled_storage_tails, missing);
            assert_eq!(counts.unresolved_storage_tails, 0);
            assert_eq!(counts.comparison_facts_checked(), missing == 0);
            for ((shape, tail), operations) in STORAGE_TAIL_KEYS.into_iter().zip([reads, writes]) {
                assert_eq!(b.modules[0].metric(tail).is_some(), operations >= 100);
                let mut wrong_rank = b.clone();
                wrong_rank.modules[0].context["io_counts"][shape]["p99_rank"] = json!(0);
                assert!(check_bundle(&wrong_rank, None).is_err());
                if operations < 100 {
                    let mut silent = b.clone();
                    silent.modules[0]
                        .warnings
                        .retain(|w| w.metric_key.as_deref() != Some(tail));
                    if silent.modules[0].warnings.is_empty() {
                        silent.modules[0].status = ModuleStatus::Completed;
                    }
                    assert_eq!(check_bundle(&silent, None).unwrap_err().field, "samples");
                }
            }
        }
    }

    #[test]
    fn undersampled_storage_tail_is_a_coverage_gap_even_with_a_verified_disk() {
        for read in [false, true] {
            let mut b = quick_bundle(one_short_storage_tail(read));
            bind_cycles(&mut b);
            b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
            b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
            let checked = crate::verify_offline(&b);
            assert_eq!(checked.signature_valid, Some(true));
            assert_eq!(checked.recomputation_matched, Some(true));
            let counts = checked.evidence.unwrap();
            assert_eq!(counts.sampled_metrics, 9);
            assert_eq!(counts.undersampled_storage_tails, 1);
            assert!(
                crate::html::render(&b).contains("below 100 operations per repetition &middot; 1")
            );
            assert_eq!(counts.unresolved_storage_tails, 0);
            assert_eq!(counts.unresolved_storage_targets, 0);
            assert!(!counts.comparison_facts_checked());
            b.modules[0].warnings[0].metric_key = Some("other".into());
            assert_eq!(check_bundle(&b, None).unwrap_err().field, "samples");
        }
    }

    #[test]
    fn undersampled_storage_tail_interior_and_absent_series_cannot_establish_retention() {
        for read in [false, true] {
            for all in [false, true] {
                let mut b = endurance_bundle(6);
                b.modules.clear();
                b.run.modules = vec![bound_storage(100).module];
                for cycle in 0..6 {
                    let mut m = if all || cycle == 2 {
                        one_short_storage_tail(read)
                    } else {
                        bound_storage(100)
                    };
                    m.cycle = cycle;
                    b.modules.push(m);
                }
                bind_cycles(&mut b);
                let original = darcbench_scoring::sustained::analyse(&b.modules).unwrap();
                let report = crate::performance_diagnostics(&b);
                assert!(report.aggregate_retention.is_none());
                assert!(report
                    .metrics
                    .iter()
                    .all(|m| m.aggregate_without_metric.is_none()));
                assert_eq!(report.categories[0].compared_metrics, 9);
                assert_eq!(report.categories[0].metric_count, 10);
                let coverage = comparison_coverage(&b).unwrap();
                assert_eq!(coverage.undersampled_tails.len(), 1);
                let key = if read {
                    "latency_read_4k.p99"
                } else {
                    "latency_write_4k.p99"
                };
                assert!(coverage.undersampled_tails.contains(key));
                let missing = report.metrics.iter().find(|m| m.key.ends_with(key));
                if all {
                    assert!(missing.is_none());
                } else {
                    let missing = missing.unwrap();
                    assert_eq!(missing.observations, 5);
                    assert!(missing.retention.is_none());
                    assert!(missing.complete_endpoints.is_none());
                }
                assert_eq!(
                    darcbench_scoring::sustained::analyse(&b.modules).unwrap(),
                    original
                );
            }
        }
    }

    fn bind_cycles(b: &mut crate::Bundle) {
        for m in &mut b.modules {
            m.context.remove(crate::bundle::COMPARABILITY_CONTEXT_KEY);
        }
        let env = b.comparison_environment();
        let missing =
            crate::bundle::attach_comparability_records(&mut b.modules, &b.meta, &env, &|id| {
                let version = &b.run.modules.iter().find(|m| m.id == *id).unwrap().version;
                comparability_keys(id.as_str(), version)
                    .unwrap()
                    .iter()
                    .map(|k| k.to_string())
                    .collect()
            });
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn ordinary_disks_remain_verifiable_across_the_raid1_version_boundary() {
        for version in ["3.1.2", "3.1.3"] {
            let mut b = quick_bundle(bound_storage_at(100, version));
            bind_cycles(&mut b);
            assert!(check_bundle(&b, None).unwrap().comparison_facts_checked());
        }
    }

    #[test]
    fn storage_requires_canonical_policy_and_a_consistent_inventory_binding() {
        let b = quick_bundle(bound_storage(100));
        check_bundle(&b, None).unwrap();
        for (path, value) in [
            ("/filesystem", json!("xfs")),
            ("/mount_options", json!(["rw", "username=private"])),
            ("/super_options", json!(["rw", "rw"])),
            ("/mount_options", json!(["rw", "relatime"])),
            ("/device/name", json!("nvme9n1")),
            ("/device/name", json!("../private")),
            ("/device/size_bytes", json!(511)),
            ("/device/partition", json!(0)),
            ("/device/start_bytes", json!(512)),
        ] {
            let mut bad = b.clone();
            *bad.modules[0]
                .context
                .get_mut("scratch_mount")
                .unwrap()
                .pointer_mut(path)
                .unwrap() = value;
            assert_eq!(
                check_bundle(&bad, None).unwrap_err().field,
                "context.scratch_mount",
                "{path}"
            );
        }
        for remove in ["device", "partition"] {
            let mut bad = b.clone();
            let mount = bad.modules[0].context.get_mut("scratch_mount").unwrap();
            let section = if remove == "device" {
                mount
            } else {
                &mut mount["device"]
            };
            section.as_object_mut().unwrap().remove(remove);
            assert_eq!(
                check_bundle(&bad, None).unwrap_err().field,
                "context.scratch_mount"
            );
        }
        let mut bad = b.clone();
        bad.modules[0]
            .context
            .insert("scratch_mount".into(), Value::Null);
        assert_eq!(
            check_bundle(&bad, None).unwrap_err().field,
            "context.scratch_mount"
        );
        let mut bad = b;
        let disks = &mut bad.environment.storage.devices;
        disks.push(disks.iter().find(|d| d.name == "nvme0n1").unwrap().clone());
        bad.run.environment_digest = bad.environment.performance_digest();
        assert_eq!(
            check_bundle(&bad, None).unwrap_err().field,
            "context.scratch_mount"
        );
    }

    #[test]
    fn the_partition_itself_must_fit_the_fixture_and_required_free_space() {
        let check = |bytes| {
            let mut b = quick_bundle(bound_storage(100));
            let m = &mut b.modules[0];
            assert_eq!(m.context["plan"]["fixture_bytes"], 512 << 20);
            let device = &mut m.context.get_mut("scratch_mount").unwrap()["device"];
            device["partition"] = json!(1);
            device["start_bytes"] = json!(1 << 20);
            device["size_bytes"] = json!(bytes);
            check_bundle(&b, None).map(|_| ())
        };
        let required = 4_u64 << 30;
        check(required).unwrap();
        for bytes in [512, 512 << 20, required - 512] {
            assert_eq!(check(bytes).unwrap_err().field, "context.scratch_mount");
        }
    }

    fn mirrored_cycles() -> crate::Bundle {
        let mut b = comparable_cycles();
        let array_bytes = 4_u64 << 30;
        let mut array = b.environment.storage.devices[0].clone();
        array.name = "md0".into();
        array.transport = "md".into();
        array.size_bytes = array_bytes;
        b.environment.storage.devices.push(array);
        b.run.environment_digest = b.environment.performance_digest();
        b.run.modules[0].version = "3.1.3".into();
        for m in b.modules.iter_mut().step_by(2) {
            m.module.version = "3.1.3".into();
            m.context.insert("workload_version".into(), json!("3.1.3"));
            let device = &mut m.context.get_mut("scratch_mount").unwrap()["device"];
            let mut other = device.clone();
            other["name"] = json!("nvme1n1");
            *device = json!({
                "name":"md0", "disk_bytes":array_bytes, "metadata_version":"1.2",
                "bitmap_chunk_bytes":null,
                "raid1":[
                    {"extent":device,"offset_bytes":1<<20,"usable_bytes":array_bytes},
                    {"extent":other,"offset_bytes":2<<20,"usable_bytes":array_bytes}
                ]
            });
        }
        bind_cycles(&mut b);
        b
    }

    #[test]
    fn raid1_requires_current_evidence_and_all_three_inventory_slots() {
        let b = mirrored_cycles();
        assert!(check_bundle(&b, None).unwrap().comparison_facts_checked());
        for (path, value) in [
            ("/name", json!("md000")),
            ("/disk_bytes", json!(8_u64 << 30)),
            ("/metadata_version", json!("external:/private")),
            ("/bitmap_chunk_bytes", json!(511)),
            ("/raid1/0/extent/name", json!("nvme1n1")),
            ("/raid1/1/extent/name", json!("nvme2n1")),
            ("/raid1/1/extent/disk_bytes", json!(960197124608_u64)),
            ("/raid1/0/offset_bytes", json!(u64::MAX - 511)),
            ("/raid1/1/usable_bytes", json!((4_u64 << 30) - 1024)),
        ] {
            let mut bad = b.clone();
            let device = &mut bad.modules[0].context.get_mut("scratch_mount").unwrap()["device"];
            *device.pointer_mut(path).unwrap() = value;
            bind_cycles(&mut bad);
            assert_eq!(
                check_bundle(&bad, None).unwrap_err().field,
                "context.scratch_mount",
                "{path}"
            );
        }
        let mut legacy = b;
        legacy.run.modules[0].version = "3.1.2".into();
        for m in legacy.modules.iter_mut().step_by(2) {
            m.module.version = "3.1.2".into();
            m.context.insert("workload_version".into(), json!("3.1.2"));
        }
        bind_cycles(&mut legacy);
        assert_eq!(
            check_bundle(&legacy, None).unwrap_err().field,
            "context.scratch_mount"
        );
    }

    #[test]
    fn raid1_policy_changes_survive_an_intermediate_unknown_target() {
        let mut b = mirrored_cycles();
        b.modules[2].context.get_mut("scratch_mount").unwrap()["device"] = Value::Null;
        bind_cycles(&mut b);
        let counts = check_bundle(&b, None).unwrap();
        assert_eq!(counts.unresolved_storage_targets, 1);
        assert_eq!(counts.changed_comparability_modules, 0);
        assert!(!counts.comparison_facts_checked());
        for path in ["/bitmap_chunk_bytes", "/raid1/0/offset_bytes"] {
            let mut changed = b.clone();
            for i in [4, 6] {
                let device =
                    &mut changed.modules[i].context.get_mut("scratch_mount").unwrap()["device"];
                *device.pointer_mut(path).unwrap() = json!(65536);
            }
            bind_cycles(&mut changed);
            let changed_counts = check_bundle(&changed, None).unwrap();
            assert_eq!(changed_counts.changed_comparability_modules, 1);
            assert_eq!(changed_counts.unresolved_storage_targets, 1);
        }
    }

    #[test]
    fn storage_policy_and_device_evidence_survive_missing_intermediate_reads() {
        let mut b = comparable_cycles();
        assert!(check_bundle(&b, None).unwrap().comparison_facts_checked());
        for index in [0, 4] {
            b.modules[index].context.get_mut("scratch_mount").unwrap()["device"] = Value::Null;
        }
        bind_cycles(&mut b);
        let partial = check_bundle(&b, None).unwrap();
        assert_eq!(partial.unresolved_storage_targets, 2);
        assert_eq!(partial.changed_comparability_modules, 0);
        assert_eq!(partial.missing_comparability_records, 0);
        assert!(!partial.comparison_facts_checked());
        let diagnostics = crate::performance_diagnostics(&b);
        assert!(diagnostics.aggregate_retention.is_none());
        for m in diagnostics.metrics {
            assert_eq!(m.retention.is_some(), m.key.starts_with("cpu.mixed/"));
        }
        for (path, value) in [
            ("/device/name", json!("nvme1n1")),
            ("/mount_options", json!(["noatime", "rw"])),
            ("/super_options", json!(["data=journal", "rw"])),
        ] {
            let mut changed = b.clone();
            *changed.modules[6]
                .context
                .get_mut("scratch_mount")
                .unwrap()
                .pointer_mut(path)
                .unwrap() = value;
            assert!(check_bundle(&changed, None).is_err());
            bind_cycles(&mut changed);
            let counts = check_bundle(&changed, None).unwrap();
            assert_eq!(counts.changed_comparability_modules, 1);
            assert_eq!(counts.unresolved_storage_targets, 2);
        }
    }

    fn buffered_first_cycle(b: &mut crate::Bundle) {
        let m = &mut b.modules[0];
        m.context.get_mut("plan").unwrap()["direct_io"] = json!(false);
        warn(m, None, WarningCode::ValidationFailed);
    }

    #[test]
    fn inventory_gaps_count_distinct_relevant_fields_once_per_run() {
        let mut b = comparable_cycles();
        b.environment.gaps.clear();
        for field in [
            "platform.kernel_release",
            "cpu.proc_stat_cpu_count",
            "memory.available_bytes",
            "platform.cgroup_mem_available_bytes",
            "storage.devices",
            "storage.devices",
            "network.interfaces",
            "software.listening_tcp_ports",
            "future.agent",
        ] {
            b.environment.gaps.push(darcbench_inventory::Gap {
                field: field.into(),
                reason: "fixture".into(),
            });
        }
        b.environment.platform.cgroup_mem_unresolved = true;
        let coverage = comparison_coverage(&b).unwrap();
        assert_eq!(coverage.system_inventory_gaps, 5);
        assert_eq!(coverage.cpu_allocation_gaps, 0);

        let mut historical: crate::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        historical.environment.gaps.clear();
        let initial = comparison_coverage(&historical)
            .unwrap()
            .system_inventory_gaps;
        historical.environment.gaps.push(darcbench_inventory::Gap {
            field: "network.interfaces".into(),
            reason: "fixture".into(),
        });
        assert_eq!(
            comparison_coverage(&historical)
                .unwrap()
                .system_inventory_gaps,
            initial + 1
        );
    }

    #[test]
    fn missing_inventory_withholds_only_the_relevant_cycle_contrasts() {
        let mut b = comparable_cycles();
        let key = crate::AgentKey::generate().unwrap();
        b.environment.gaps.clear();
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        let mut add = |name: &str| {
            b.environment.gaps.push(darcbench_inventory::Gap {
                field: name.into(),
                reason: "fixture".into(),
            });
            b.sign(&key).unwrap();
            let checked = crate::verify_offline(&b);
            assert_eq!(checked.recomputation_matched, Some(true));
            let coverage = checked.evidence.unwrap();
            let report = crate::performance_diagnostics(&b);
            let retained = |prefix: &str| {
                report
                    .metrics
                    .iter()
                    .any(|m| m.key.starts_with(prefix) && m.retention.is_some())
            };
            (
                coverage.comparison_facts_checked(),
                retained("cpu.mixed/"),
                retained("storage.mixed/"),
                report.aggregate_retention.is_some(),
            )
        };
        assert_eq!(add("network.interfaces"), (true, true, true, true));
        assert_eq!(
            add("software.listening_tcp_ports"),
            (true, true, true, true)
        );
        assert_eq!(add("storage.devices"), (false, true, false, false));
        assert_eq!(add("platform.kernel_release"), (false, false, false, false));
    }

    #[test]
    fn matching_fingerprints_cannot_establish_an_explicitly_unknown_cpu_allocation() {
        let mut b = comparable_cycles();
        // The historical CPU guard permits this case. A current storage
        // cycle would independently fail the fixed-allocation guard.
        b.run.modules.retain(|m| m.id.as_str() == "cpu.mixed");
        b.modules.retain(|m| m.module.id.as_str() == "cpu.mixed");
        let key = crate::AgentKey::generate().unwrap();
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&key).unwrap();
        let baseline = crate::verify_offline(&b);
        assert!(baseline.evidence.unwrap().comparison_facts_checked());
        for (field, expected) in [
            ("platform.cgroup_cpu_limit", 1),
            ("cpu.affinity_cpu_ids", 2),
            ("cpu.affinity_cpu_ids", 2),
            ("cpu.logical_cpus", 3),
        ] {
            b.environment.gaps.push(darcbench_inventory::Gap {
                field: field.into(),
                reason: "unreadable".into(),
            });
            b.sign(&key).unwrap();
            let checked = crate::verify_offline(&b);
            assert_eq!(checked.signature_valid, Some(true));
            assert_eq!(checked.recomputation_matched, Some(true));
            let evidence = checked.evidence.unwrap();
            assert_eq!(evidence.missing_comparability_records, 0);
            assert_eq!(evidence.cpu_allocation_gaps, expected);
            assert!(!evidence.comparison_facts_checked());
            let report = crate::performance_diagnostics(&b);
            assert!(report.aggregate_retention.is_none());
            assert!(!report.metrics.is_empty());
            assert!(report.metrics.iter().all(|m| m.retention.is_none()));
        }
    }

    #[test]
    fn a_flat_alias_cannot_mask_a_change_of_io_method() {
        let mut b = comparable_cycles();
        buffered_first_cycle(&mut b);
        let m = &mut b.modules[0];
        m.context.insert("plan.direct_io".into(), json!(true));
        // The original record still asserts direct I/O. Even a self-consistent
        // fingerprint cannot bind the same key to two sources.
        for keep_record in [true, false] {
            if !keep_record {
                b.modules[0]
                    .context
                    .remove(crate::bundle::COMPARABILITY_CONTEXT_KEY);
            }
            assert_eq!(
                comparison_coverage(&b).unwrap_err().field,
                "context.darcbench.comparability"
            );
        }
    }

    #[test]
    fn missing_facts_withhold_only_the_affected_comparisons() {
        let complete = comparable_cycles();
        assert!(crate::performance_diagnostics(&complete)
            .aggregate_retention
            .is_some());
        for unknown in [false, true] {
            let mut b = complete.clone();
            let m = &mut b.modules[0];
            m.context.remove(crate::bundle::COMPARABILITY_CONTEXT_KEY);
            if unknown {
                m.context.insert("filesystem".into(), json!("unknown"));
                m.context.insert("scratch_mount".into(), Value::Null);
                warn(m, None, WarningCode::ValidationFailed);
            }
            b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
            b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
            let checked = crate::verify_offline(&b);
            assert_eq!(checked.evidence.unwrap().missing_comparability_records, 1);
            assert_eq!(checked.recomputation_matched, Some(true));
            assert_eq!(checked.signature_valid, Some(true));
            assert!(b.scores.sustained.is_some());
            let d = crate::performance_diagnostics(&b);
            assert!(d.changed_modules.is_empty());
            assert_eq!(d.incomplete_modules, ["storage.mixed"]);
            assert!(d.aggregate_retention.is_none());
            for m in &d.metrics {
                assert!(m.aggregate_without_metric.is_none());
                if m.key.starts_with("storage.mixed/") {
                    assert!(!m.consistent_series);
                    assert!(m.retention.is_none() && m.spread.is_none());
                    assert!(m.usable_samples > 0);
                } else {
                    assert!(m.consistent_series && m.retention.is_some());
                }
            }
            let html = crate::html::render(&b);
            assert!(html.contains("Incomplete workload settings"));
            assert!(!html.contains("Sustained Performance Score"));
        }
    }

    #[test]
    fn a_changed_sha_feature_mask_cannot_support_retention_even_with_valid_scores() {
        let mut b = comparable_cycles();
        let cpu = &mut b.environment.cpu;
        cpu.affinity_cpu_ids = Some((0..cpu.logical_cpus).collect());
        cpu.affinity_cpu_count = Some(cpu.logical_cpus);
        b.run.environment_digest = b.environment.performance_digest();
        let template = super::tests::frozen_fixture("cpu.mixed");
        b.run.modules[1] = template.module.clone();
        for module in b
            .modules
            .iter_mut()
            .filter(|m| m.module.id == template.module.id)
        {
            let cycle = module.cycle;
            *module = template.clone();
            module.cycle = cycle;
        }
        bind_cycles(&mut b);
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        let key = crate::AgentKey::generate().unwrap();
        b.sign(&key).unwrap();
        let before = crate::verify_offline(&b);
        assert!(before.evidence.unwrap().comparison_facts_checked());
        let m = &mut b.modules[3];
        let dispatch = m.context.get_mut("isa_dispatch").unwrap();
        dispatch["ssse3"] = false.into();
        dispatch["sha256_acceleration_eligible"] = false.into();
        // These two fields were signed separately from the 1.1.2 fingerprint.
        b.sign(&key).unwrap();
        let after = crate::verify_offline(&b);
        assert_eq!(after.signature_valid, Some(true));
        assert_eq!(after.recomputation_matched, Some(true));
        let counts = after.evidence.unwrap();
        assert_eq!(counts.changed_comparability_modules, 1);
        assert!(!counts.comparison_facts_checked());
        let report = crate::performance_diagnostics(&b);
        assert_eq!(report.changed_modules, ["cpu.mixed"]);
        assert!(report.aggregate_retention.is_none());
        for m in report.metrics {
            if m.key.starts_with("cpu.mixed/") {
                assert!(!m.consistent_series && m.retention.is_none());
            } else {
                assert!(m.consistent_series && m.retention.is_some());
            }
        }
    }

    #[test]
    fn a_changed_configuration_preserves_signed_arithmetic_but_precludes_comparison() {
        let mut b = comparable_cycles();
        buffered_first_cycle(&mut b);
        bind_cycles(&mut b);
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let verified = crate::verify_offline(&b);
        let counts = verified.evidence.unwrap();
        assert!(counts.all_contracts_checked());
        assert_eq!(counts.missing_comparability_records, 0);
        assert_eq!(counts.changed_comparability_modules, 1);
        assert!(!counts.comparison_facts_checked());
        assert_eq!(verified.recomputation_matched, Some(true));
        assert_eq!(verified.signature_valid, Some(true));
        assert!(b.scores.sustained.is_some());
        let diagnostics = crate::performance_diagnostics(&b);
        assert_eq!(diagnostics.changed_modules, ["storage.mixed"]);
        assert!(diagnostics.aggregate_retention.is_none());
        for m in diagnostics.metrics {
            assert!(m.aggregate_without_metric.is_none());
            if m.key.starts_with("storage.mixed/") {
                assert!(!m.consistent_series && m.retention.is_none() && m.spread.is_none());
            } else {
                assert!(m.consistent_series && m.retention.is_some());
            }
        }
        assert!(crate::html::render(&b).contains("Workload settings changed between cycles"));
    }

    #[test]
    fn web_response_time_cannot_exceed_available_worker_time_plus_slip() {
        let mut m = web_fixture();
        // 150 successful requests, 300 ms, 8 workers, 15 ms total slip.
        // Each duration is plausible on its own. Their sum is impossible.
        let warmup = &mut m.context.get_mut("latency_attempts").unwrap()[0];
        warmup["response_sum_ms"] = json!(3000.0);
        warmup["response_p99_ms"] = json!(20.0);
        for metric in m
            .metrics
            .iter_mut()
            .filter(|m| m.key.starts_with("latency."))
        {
            metric.samples[0].value = 20.0;
        }
        rejected_after_signing(m, "context.latency_attempts");
    }

    #[test]
    fn web_requires_boolean_false_for_tls_resumption() {
        let mut m = web_fixture();
        inspect(&m).unwrap();
        m.context.remove("tls_resumption");
        rejected_after_signing(m.clone(), "context.tls_resumption");
        for value in [json!(true), json!("false"), json!(0), Value::Null] {
            m.context.insert("tls_resumption".into(), value);
            assert_eq!(inspect(&m).unwrap_err().field, "context.tls_resumption");
        }
    }

    #[test]
    fn web_checks_counts_time_retry_selection_and_percentile_ties() {
        let m = web_fixture();
        assert_eq!(inspect(&m).unwrap().sampled_metrics, 7);
        for (attempts, pointer, value) in [
            (
                "capacity_attempts",
                "/throughput.medium/0/completed",
                json!(1999),
            ),
            (
                "capacity_attempts",
                "/connections.tls/2/seconds",
                json!(0.1),
            ),
            ("latency_probes", "/0/worker_starvation", json!(15)),
            ("latency_probes", "/0/slip_mean_ms", json!(0.0)),
            ("latency_attempts", "/3/slip_p99_ms", json!(1.1)),
            ("latency_attempts", "/3/slip_mean_ms", json!(0.0)),
            ("latency_probes", "/1/offered_rate_per_s", json!(499.0)),
            ("latency_attempts", "/3/rep", json!(3)),
            ("latency_attempts", "/3/scheduled", json!(151)),
            ("latency_attempts", "/3/completed", json!(149)),
            ("latency_attempts", "/3/response_sum_ms", json!(149.0)),
            ("latency_attempts", "/3/p99_equal", json!(148)),
            ("latency_attempts", "/3/achieved_rate_per_s", json!(620.0)),
        ] {
            let mut invalid = m.clone();
            *invalid
                .context
                .get_mut(attempts)
                .unwrap()
                .pointer_mut(pointer)
                .unwrap() = value;
            assert!(inspect(&invalid).is_err(), "{pointer}");
        }
        let mut bad = m.clone();
        let attempt = &mut bad.context.get_mut("latency_attempts").unwrap()[0];
        attempt["p99_less"] = json!(148);
        attempt["p99_equal"] = json!(2);
        assert_eq!(inspect(&bad).unwrap_err().field, "context.latency_attempts");
        let mut bad = m.clone();
        bad.metrics.last_mut().unwrap().samples[1].duration_ms += 0.1;
        assert_eq!(inspect(&bad).unwrap_err().field, "samples");
        // 15,030 ms capacity + 600 ms probes + 1,920 ms latency.
        let mut short = m;
        short.duration_ms = 17_550.0;
        inspect(&short).unwrap();
        short.duration_ms -= 1.0;
        assert_eq!(inspect(&short).unwrap_err().field, "duration_ms");
    }

    #[test]
    fn an_idle_capacity_window_is_not_evidence_of_an_error_free_web_run() {
        let mut module = web_fixture();
        let key = "connections.tls";
        let attempts = &mut module.context.get_mut("capacity_attempts").unwrap()[key];
        for i in [3, 4] {
            attempts[i]["completed"] = json!(0);
            module.metrics[2].samples[i].value = 0.0;
        }
        module.metrics[2].summary = summarize(&[4000.0; 3]).unwrap();
        assert_eq!(module.metrics[2].summary.cv, Some(0.0));
        let mut b = quick_bundle(module);
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let checked = crate::verify_offline(&b);
        assert_eq!(checked.signature_valid, Some(true));
        assert_eq!(checked.recomputation_matched, Some(true));
        let counts = checked.evidence.unwrap();
        assert_eq!(counts.sampled_metrics, 7);
        assert_eq!(counts.empty_web_capacity_windows, 2);
        assert!(!counts.comparison_facts_checked());
        assert!(checked.verdict.reasons.iter().any(|reason| matches!(
            reason,
            darcbench_protocol::VerdictReason::LoadGeneratorSaturated { module }
                if module.as_str() == "web.static"
        )));
        let report = crate::performance_diagnostics(&b);
        for metric in &report.metrics {
            if metric.key == "web.static/connections.tls" {
                assert!(!metric.consistent_series);
                assert_eq!(metric.failed_samples, 2);
                assert!(metric.spread.is_none() && metric.retention.is_none());
            } else {
                assert!(metric.consistent_series, "{}", metric.key);
            }
        }
        assert_eq!(report.metrics.len(), 7);
    }

    #[test]
    fn empty_warmups_and_failed_requests_are_distinct_from_idle_measured_windows() {
        let mut module = web_fixture();
        let key = "requests.small_keepalive";
        let attempts = &mut module.context.get_mut("capacity_attempts").unwrap()[key];
        attempts[0]["completed"] = json!(0);
        attempts[1]["completed"] = json!(0);
        attempts[1]["errors"] = json!(1);
        assert_eq!(super::idle_web_windows(&module).count(), 0);
        module.context.get_mut("capacity_attempts").unwrap()[key][1]["errors"] = json!(0);
        let report = crate::performance_diagnostics(&quick_bundle(module));
        for metric in &report.metrics {
            let depends_on_capacity = metric.key.ends_with(key) || metric.key.contains("/latency.");
            assert_eq!(
                metric.consistent_series, !depends_on_capacity,
                "{}",
                metric.key
            );
        }
    }

    pub(super) fn clock_web_fixture() -> ModuleResult {
        let mut m = web_fixture();
        m.module.version = "2.1.0".into();
        m.context.insert("workload_version".into(), json!("2.1.0"));
        m.context.insert(
            "process_cpu_clock".into(),
            json!("CLOCK_PROCESS_CPUTIME_ID"),
        );
        for row in m
            .context
            .get_mut("latency_attempts")
            .unwrap()
            .as_array_mut()
            .unwrap()
        {
            row["window_ns"] = json!(300_000_000_u64);
            row["process_cpu_ns"] = json!(405_000_000_u64);
        }
        m
    }

    pub(super) fn capacity_web_fixture() -> ModuleResult {
        let mut m = clock_web_fixture();
        m.module.version = "2.2.0".into();
        m.context.insert("workload_version".into(), json!("2.2.0"));
        let map = m
            .context
            .get_mut("capacity_attempts")
            .unwrap()
            .as_object_mut()
            .unwrap();
        for shape in map.values_mut() {
            for row in shape.as_array_mut().unwrap() {
                row["window_ns"] = json!(500_000_000_u64);
                let cpu = if row["warmup"] == true {
                    2_000_000_000_u64
                } else {
                    750_000_000_u64
                };
                row["process_cpu_ns"] = json!(cpu);
                row["process_cpu_pct"] = json!(cpu as f64 / 500_000_000.0 * 100.);
            }
        }
        m
    }

    #[test]
    fn unresolved_successful_web_timings_cannot_look_stable_after_filtering() {
        for missing_mean in [false, true] {
            let mut m = clock_web_fixture();
            let row = &mut m.context.get_mut("latency_attempts").unwrap()[2];
            // Either one 150 ms success and 149 zero timers, or all zeros.
            // The first case still has an observed mean of 1 ms.
            row["slip_mean_ms"] = json!(0.);
            row["slip_p99_ms"] = json!(0.);
            row["response_p99_ms"] = json!(0.);
            row["p99_equal"] = json!(if missing_mean { 150 } else { 149 });
            if missing_mean {
                row["response_sum_ms"] = json!(0.);
            }
            for metric in &mut m.metrics {
                if metric.key == "latency.small_p99"
                    || (missing_mean && metric.key == "latency.small_mean")
                {
                    metric.samples[2].value = 0.;
                    metric.summary = summarize(&[1.; 4]).unwrap();
                    assert_eq!(metric.summary.cv, Some(0.));
                }
            }
            let mut b = quick_bundle(m);
            b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
            b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
            let checked = crate::verify_offline(&b);
            assert_eq!(checked.signature_valid, Some(true));
            assert_eq!(checked.recomputation_matched, Some(true));
            let counts = checked.evidence.unwrap();
            assert_eq!(counts.sampled_metrics, 7);
            assert_eq!(
                counts.unresolved_web_latencies,
                1 + usize::from(missing_mean)
            );
            assert!(!counts.comparison_facts_checked());
            let report = crate::performance_diagnostics(&b);
            for metric in &report.metrics {
                let unresolved = metric.key.ends_with("latency.small_p99")
                    || (missing_mean && metric.key.ends_with("latency.small_mean"));
                assert_eq!(metric.consistent_series, !unresolved, "{}", metric.key);
                if unresolved {
                    assert_eq!(metric.failed_samples, 1);
                    assert!(metric.spread.is_none());
                }
            }
            assert!(checked.verdict.reasons.iter().any(|reason| matches!(
                reason,
                darcbench_protocol::VerdictReason::ModuleDegraded { module, .. }
                    if module.as_str() == "web.static"
            )));
        }
    }

    #[test]
    fn current_web_contract_withholds_only_the_unresolved_latency_series() {
        for version in ["2.1.1", "2.1.2", "2.2.0"] {
            web_contract_withholds_only_the_unresolved_latency_series(version);
        }
    }

    fn web_contract_withholds_only_the_unresolved_latency_series(version: &str) {
        let mut m = if version == "2.2.0" {
            capacity_web_fixture()
        } else {
            clock_web_fixture()
        };
        m.module.version = version.into();
        m.context.insert("workload_version".into(), json!(version));
        inspect(&m).unwrap();
        for i in 0..2 {
            let row = &mut m.context.get_mut("latency_attempts").unwrap()[i];
            row["slip_mean_ms"] = json!(0.);
            row["slip_p99_ms"] = json!(0.);
            row["response_p99_ms"] = json!(0.);
            row["p99_equal"] = json!(149);
            m.metrics[6].samples[i].value = 0.;
            if i == 0 {
                inspect(&m).unwrap();
            }
        }
        let tail = "latency.small_p99";
        m.metrics[6].summary = summarize(&[1.; 4]).unwrap();
        assert!(inspect(&m).is_err());
        warn(&mut m, Some(tail), WarningCode::ValidationFailed);
        assert!(
            inspect(&m).is_err(),
            "a warning cannot make this rank usable"
        );
        m.metrics.retain(|metric| metric.key != tail);
        m.warnings.clear();
        warn(
            &mut m,
            Some("latency.small_mean"),
            WarningCode::ValidationFailed,
        );
        assert!(inspect(&m).is_err());
        warn(&mut m, Some(tail), WarningCode::ValidationFailed);
        inspect(&m).unwrap();
        assert_eq!(
            super::unresolved_web_latencies(&m).collect::<Vec<_>>(),
            [tail]
        );
        let mut b = quick_bundle(m);
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let checked = crate::verify_offline(&b);
        assert_eq!(checked.recomputation_matched, Some(true));
        assert_eq!(checked.evidence.unwrap().unresolved_web_latencies, 1);
        assert!(crate::html::render(&b).contains("<td>unresolved</td>"));
    }

    #[test]
    fn zero_web_warmups_and_empty_latency_windows_are_not_timer_failures() {
        let mut m = clock_web_fixture();
        for i in 0..2 {
            let row = &mut m.context.get_mut("latency_attempts").unwrap()[i];
            row["response_sum_ms"] = json!(0.);
            row["response_p99_ms"] = json!(0.);
            if i == 1 {
                row["completed"] = json!(0);
            }
        }
        assert_eq!(super::unresolved_web_latencies(&m).count(), 0);
    }

    #[test]
    fn capacity_clocks_are_checked_including_warmups_and_old_versions_need_no_new_fields() {
        let m = capacity_web_fixture();
        inspect(&m).unwrap();
        for (key, array) in m.context["capacity_attempts"].as_object().unwrap() {
            for rep in [0, array.as_array().unwrap().len() - 1] {
                for (field, bad) in [
                    ("window_ns", json!(499_999_999)),
                    ("window_ns", json!(0)),
                    ("process_cpu_ns", json!(-1)),
                    ("process_cpu_ns", json!(0)),
                    ("process_cpu_ns", Value::Null),
                    ("process_cpu_pct", json!(99.5)),
                    ("process_cpu_pct", Value::Null),
                ] {
                    let mut changed = m.clone();
                    let row = &mut changed.context.get_mut("capacity_attempts").unwrap()[key][rep];
                    row[field] = bad;
                    assert_eq!(
                        inspect(&changed).unwrap_err().field,
                        "context.capacity_attempts"
                    );
                    changed.context.get_mut("capacity_attempts").unwrap()[key][rep]
                        .as_object_mut()
                        .unwrap()
                        .remove(field);
                    assert!(inspect(&changed).is_err());
                }
            }
        }
        for version in ["2.1.0", "2.1.1", "2.1.2"] {
            let mut legacy = clock_web_fixture();
            legacy.module.version = version.into();
            legacy
                .context
                .insert("workload_version".into(), json!(version));
            inspect(&legacy).unwrap();
            assert!(capacity_diagnostics(&legacy).is_none());
        }
    }

    #[test]
    fn capacity_totals_include_all_measured_windows_or_suppress_the_affected_estimate() {
        let mut m = capacity_web_fixture();
        let key = "throughput.large";
        let shape = |m: &ModuleResult| {
            capacity_diagnostics(m)
                .unwrap()
                .shapes
                .into_iter()
                .find(|s| s.key == key)
                .unwrap()
        };
        let large = shape(&m);
        assert_eq!(
            (large.repetitions, large.cpu_windows, large.empty_windows),
            (5, 5, 0)
        );
        assert_eq!((large.completed, large.body_bytes), (10_000, 10_000 << 20));
        assert_eq!(large.window_ns, 2_500_000_000);
        assert_eq!(large.process_cpu_ns, Some(3_750_000_000));
        assert_eq!(large.process_cpu_pct, Some(150.0));
        assert_eq!(large.cpu_us_per_success, Some(375.0));
        for reason in ["errors", "completed", "process_cpu_ns"] {
            let mut bad = m.clone();
            let row = &mut bad.context.get_mut("capacity_attempts").unwrap()[key][2];
            row[reason] = json!(u32::from(reason == "errors"));
            if reason == "process_cpu_ns" {
                row["process_cpu_pct"] = json!(0.0);
                inspect(&bad).unwrap();
            }
            let partial = shape(&bad);
            assert!(partial.process_cpu_pct.is_some());
            assert!(partial.cpu_us_per_success.is_none());
        }
        let set_missing = |module: &mut ModuleResult, rep: usize| {
            let row = &mut module.context.get_mut("capacity_attempts").unwrap()[key][rep];
            row["process_cpu_ns"] = Value::Null;
            row["process_cpu_pct"] = Value::Null;
        };
        set_missing(&mut m, 0);
        assert!(inspect(&m).is_err());
        warn(
            &mut m,
            Some("latency.small_mean"),
            WarningCode::Informational,
        );
        m.status = ModuleStatus::Completed;
        assert!(inspect(&m).is_err());
        m.warnings.last_mut().unwrap().metric_key = Some(key.into());
        inspect(&m).unwrap();
        assert_eq!(shape(&m), large);
        set_missing(&mut m, 2);
        inspect(&m).unwrap();
        let partial = shape(&m);
        assert_eq!(partial.cpu_windows, 4);
        assert!(partial.process_cpu_ns.is_none());
        assert!(partial.process_cpu_pct.is_none());
        assert!(partial.cpu_us_per_success.is_none());
        assert_eq!(partial.body_bytes, large.body_bytes);
        m.context.get_mut("capacity_attempts").unwrap()[key][2]
            .as_object_mut()
            .unwrap()
            .remove("process_cpu_ns");
        assert!(inspect(&m).is_err());
    }

    #[test]
    fn web_cpu_requires_replayable_windows_and_explicitly_missing_observations() {
        let mut m = clock_web_fixture();
        inspect(&m).unwrap();
        for (key, value) in [
            ("window_ns", json!(299_999_999_u64)),
            ("window_ns", json!(0)),
            ("process_cpu_pct", json!(13.5)),
            ("process_cpu_ns", json!(0)),
            ("process_cpu_ns", Value::Null),
            ("process_cpu_pct", Value::Null),
            ("achieved_rate_per_s", json!(499.99)),
        ] {
            let mut changed = m.clone();
            changed.context.get_mut("latency_attempts").unwrap()[2][key] = value;
            assert!(inspect(&changed).is_err(), "unchecked {key}");
        }
        let attempts = m.context.get_mut("latency_attempts").unwrap();
        attempts[1]["process_cpu_ns"] = Value::Null;
        attempts[1]["process_cpu_pct"] = Value::Null;
        assert!(inspect(&m).is_err());
        m.warnings.push(Warning {
            code: WarningCode::Informational,
            message: String::new(),
            metric_key: Some("latency.small_mean".into()),
        });
        inspect(&m).unwrap();
        m.context.remove("process_cpu_clock");
        assert!(inspect(&m).is_err());
        let mut legacy = web_fixture();
        legacy.context.get_mut("latency_attempts").unwrap()[0]["process_cpu_pct"] = Value::Null;
        assert!(inspect(&legacy).is_err());
    }

    #[test]
    fn new_web_windows_require_a_metric_specific_dispatch_warning() {
        let mut m = web_fixture();
        m.module.version = "2.0.1".into();
        m.context.insert("workload_version".into(), json!("2.0.1"));
        let key = "connections.tls";
        for i in [0, 1] {
            m.context.get_mut("capacity_attempts").unwrap()[key][i]["completed"] = json!(0);
            m.metrics[2].samples[i].value = 0.0;
            if i == 0 {
                inspect(&m).unwrap();
            }
        }
        m.metrics[2].summary = summarize(&[4000.0; 4]).unwrap();
        assert!(inspect(&m).is_err());
        warn(&mut m, Some(key), WarningCode::ValidationFailed);
        warn(
            &mut m,
            Some("connections.plaintext"),
            WarningCode::GeneratorSaturated,
        );
        assert!(inspect(&m).is_err());
        m.warnings.clear();
        warn(&mut m, Some(key), WarningCode::GeneratorSaturated);
        inspect(&m).unwrap();
        m.status = ModuleStatus::Completed;
        assert!(inspect(&m).is_err());
    }

    #[test]
    fn web_requires_warnings_for_errors_and_a_missing_capacity_series() {
        let mut m = web_fixture();
        m.context.get_mut("capacity_attempts").unwrap()["connections.tls"][1]["errors"] = json!(2);
        assert!(inspect(&m).is_err());
        warn(
            &mut m,
            Some("connections.tls"),
            WarningCode::ValidationFailed,
        );
        inspect(&m).unwrap();

        for i in 3..6 {
            m.context.get_mut("capacity_attempts").unwrap()["requests.small_keepalive"][i]
                ["completed"] = json!(0);
        }
        m.metrics
            .retain(|s| s.key != "requests.small_keepalive" && !s.key.starts_with("latency."));
        warn(
            &mut m,
            Some("requests.small_keepalive"),
            WarningCode::ValidationFailed,
        );
        warn(&mut m, None, WarningCode::ValidationFailed);
        assert!(inspect(&m).is_err());
        for key in ["latency_attempts", "latency_probes"] {
            m.context.insert(key.into(), json!([]));
        }
        for key in ["latency_load_share", "latency_offered_rate_per_s"] {
            m.context.insert(key.into(), json!(0.0));
        }
        assert_eq!(inspect(&m).unwrap().sampled_metrics, 4);
    }

    #[test]
    fn quick_web_latency_does_not_reward_survivors_after_most_requests_fail() {
        let mut m = super::contract_tests::fixture("web.static");
        let key = "latency.small_mean";
        for i in 4..=5 {
            let row = &mut m.context.get_mut("latency_attempts").unwrap()[i];
            row["completed"] = json!(1);
            row["p99_equal"] = json!(1);
            row["errors"] = json!(149);
            row["saturated"] = json!(true);
            row["achieved_rate_per_s"] = json!(1.0 / 0.3);
            row["response_sum_ms"] = json!(0.5);
            row["response_p99_ms"] = json!(0.5);
        }
        for metric in m
            .metrics
            .iter_mut()
            .filter(|m| m.key.starts_with("latency."))
        {
            metric.samples[4].value = 0.5;
            metric.samples[5].value = 0.5;
            metric.summary = summarize(&[1., 1., 1., 0.5, 0.5]).unwrap();
            metric.outliers =
                darcbench_protocol::stats::metric_outlier_indices(&metric.samples, 3.5);
        }
        warn(&mut m, Some(key), WarningCode::ValidationFailed);
        warn(
            &mut m,
            Some("latency.small_p99"),
            WarningCode::ValidationFailed,
        );
        warn(&mut m, Some(key), WarningCode::GeneratorSaturated);
        inspect(&m).unwrap();
        let b = quick_bundle(m);
        let d = crate::performance_diagnostics(&b);
        for k in [key, "latency.small_p99"] {
            let metric = d
                .metrics
                .iter()
                .find(|v| v.key == format!("web.static/{k}"))
                .unwrap();
            assert_eq!(metric.retention, None);
            assert_eq!((metric.usable_samples, metric.failed_samples), (3, 2));
            assert_eq!(metric.short_windows.as_ref().unwrap().closing_successes, 0);
        }
        assert_eq!(
            d.metrics
                .iter()
                .find(|v| v.key == "web.static/requests.small_keepalive")
                .unwrap()
                .retention,
            Some(1.0)
        );
        assert_eq!(
            d.cycles[0].web_latency.as_ref().unwrap().repetitions[4].errors,
            149
        );
    }

    #[test]
    fn web_latency_requires_a_reliable_offer_even_when_every_request_completes() {
        let mut m = super::contract_tests::fixture("web.static");
        let baseline = crate::performance_diagnostics(&quick_bundle(m.clone()));
        let key = "web.static/latency.small_mean";
        let retention = |d: &crate::PerformanceDiagnostics| {
            d.metrics.iter().find(|v| v.key == key).unwrap().retention
        };
        assert_eq!(retention(&baseline), Some(1.0));
        let row = &mut m.context.get_mut("latency_attempts").unwrap()[1];
        row["saturated"] = json!(true);
        row["slip_mean_ms"] = json!(1.1);
        row["slip_p99_ms"] = json!(1.1);
        row["response_sum_ms"] = json!(300.0);
        row["response_p99_ms"] = json!(2.0);
        for metric in m
            .metrics
            .iter_mut()
            .filter(|m| m.key.starts_with("latency."))
        {
            metric.samples[1].value = 2.0;
            metric.summary = summarize(&[2., 1., 1., 1., 1.]).unwrap();
            metric.outliers =
                darcbench_protocol::stats::metric_outlier_indices(&metric.samples, 3.5);
        }
        warn(
            &mut m,
            Some("latency.small_mean"),
            WarningCode::GeneratorSaturated,
        );
        inspect(&m).unwrap();
        let d = crate::performance_diagnostics(&quick_bundle(m));
        assert_eq!(retention(&d), None);
    }

    #[test]
    fn saturated_web_repetitions_retain_errors_and_zero_successes() {
        let mut m = web_fixture();
        let failed = &mut m.context.get_mut("latency_attempts").unwrap()[1];
        for key in [
            "completed",
            "p99_equal",
            "achieved_rate_per_s",
            "response_sum_ms",
            "response_p99_ms",
        ] {
            failed[key] = json!(0);
        }
        failed["errors"] = json!(150);
        failed["saturated"] = json!(true);
        for metric in m
            .metrics
            .iter_mut()
            .filter(|s| s.key.starts_with("latency."))
        {
            metric.samples[1].value = 0.0;
            metric.summary = summarize(&[1.0; 4]).unwrap();
        }
        warn(
            &mut m,
            Some("latency.small_mean"),
            WarningCode::ValidationFailed,
        );
        warn(
            &mut m,
            Some("latency.small_p99"),
            WarningCode::ValidationFailed,
        );
        assert!(inspect(&m).is_err());
        warn(
            &mut m,
            Some("latency.small_mean"),
            WarningCode::GeneratorSaturated,
        );
        inspect(&m).unwrap();
        m.context.get_mut("latency_attempts").unwrap()[1]["saturated"] = json!(false);
        assert!(inspect(&m).is_err());
    }

    /// Small synthetic plan with a fixed mixed stream vector, independently
    /// generated by stepping SplitMix64 through fill, offset and write words.
    pub(crate) fn storage_fixture(tail_ops: u64) -> ModuleResult {
        let mut m = result("storage.mixed", "3.0.0");
        let fixture = 512_u64 << 20;
        let mut spent = fixture;
        let mut calibration = json!({});
        let mut counts = json!({});
        let mut retention = json!({});
        for (key, limit, depth, write, tail) in [
            ("sequential_read.qd1", 2048, 1_u64, false, None),
            ("sequential_write.qd1", 240, 1, true, None),
            (
                "random_read_4k.qd1",
                131072,
                1,
                false,
                Some("latency_read_4k.p99"),
            ),
            ("random_read_4k.qd16", 131072, 16, false, None),
            (
                "random_write_4k.qd1",
                7680,
                1,
                true,
                Some("latency_write_4k.p99"),
            ),
            ("random_write_4k.qd16", 46080, 16, true, None),
            ("random_mixed_4k.qd16", 30720, 16, true, None),
            ("latency_fsync.mean", 7680, 1, true, None),
        ] {
            let ops = if tail.is_some() { tail_ops } else { depth };
            let probes = if tail.is_some() && tail_ops > 256 {
                vec![1, 16, 256]
            } else if tail.is_some() {
                vec![1, 16, 64]
            } else {
                vec![depth]
            };
            let probe_ops = probes.iter().sum::<u64>();
            let total = 64 + probe_ops + 6 * ops;
            let (writes, measured) = if key == "random_mixed_4k.qd16" {
                // Ramp 16, probe 6, warm-up 5, then 21 measured writes.
                (48, vec![1, 4, 5, 4, 7])
            } else if write {
                (total, vec![ops; 5])
            } else {
                (0, vec![0; 5])
            };
            let sequential = key.starts_with("sequential");
            let bytes = writes * if sequential { 1 << 20 } else { 4096 };
            spent += bytes;
            if write {
                retention[key] = json!(1.0);
            }
            let unit = if sequential {
                "MiB/s"
            } else if key == "latency_fsync.mean" {
                "ms"
            } else {
                "IOPS"
            };
            m.metrics.push(constant(
                key,
                unit,
                if unit == "ms" {
                    100.0
                } else {
                    10.0 * ops as f64
                },
                100.0,
                true,
            ));
            let mut observations = vec![];
            if let Some(tail_key) = tail {
                observations = vec![
                    json!({"p99_ms":0.75, "less":ops-2, "equal":2, "sum_ms":0.5 * (ops+1) as f64});
                    5
                ];
                if tail_ops >= 100 {
                    m.metrics.push(constant(tail_key, "ms", 0.75, 100.0, false));
                } else {
                    warn(&mut m, Some(tail_key), WarningCode::ValidationFailed);
                }
            }
            calibration[format!("{key}.operations")] = json!(ops);
            counts[key] = json!({
                "synchronous_jobs":depth,"ramp_operations":64,"probe_count":probes.len(),
                "probe_operations":probe_ops,"probe_batches":probes,"operations_per_repetition":ops,
                "phase_operation_limit":limit,"budget_limited":false,"operations_all_phases":total,
                "writes_all_phases":writes,"measured_write_counts":measured,"logical_write_bytes":bytes,
                "p99_rank": tail.map(|_| (99*ops).div_ceil(100)), "tail_observations":observations,
            });
        }
        m.context = json!({
            "workload_version":"3.0.0", "filesystem":"ext4", "logical_write_bytes":spent,
            "logical_write_limit_bytes":fixture + (4800_u64 << 20),
            "plan":{
                "fixture_bytes":fixture,"constrained_by_free_space":true,"direct_io":true,
                "small_block_bytes":4096,"large_block_bytes":1048576,"deep_queue_depth":16,
                "mixed_read_share_pct":70,"queue_model":"synchronous_workers",
                "offset_policy":"interleaved_stripes_with_replacement",
                "durability_operation":"random_write_4k_then_fdatasync",
                "tail_statistic":"median_of_repetition_nearest_rank_p99","minimum_tail_operations":100,
                "target_rep_ms":200,"warmup_reps":1,"measured_reps":5,
            },
            "calibration":calibration,"io_counts":counts,"short_run_retention_ratio":retention,
        }).as_object().unwrap().clone().into();
        m
    }

    pub(crate) fn quantile_fixture(n: u64) -> ModuleResult {
        let mut m = storage_fixture(n);
        m.module.version = "3.1.1".into();
        m.context.insert("workload_version".into(), json!("3.1.1"));
        let values: Vec<_> = (1..=n)
            .map(|i| {
                if i <= n * 80 / 100 {
                    0.02
                } else if i <= n * 98 / 100 {
                    0.04
                } else if i <= n * 998 / 1000 {
                    0.06
                } else {
                    0.08
                }
            })
            .collect();
        let point = |permille: u64| {
            let rank = (n * permille).div_ceil(1000);
            let value = values[rank as usize - 1];
            json!({
                "permille":permille, "rank":rank, "value_ms":value,
                "less":values.iter().filter(|&&t| t < value).count(),
                "equal":values.iter().filter(|&&t| t == value).count(),
            })
        };
        let extra: Vec<_> = [500, 950, 999]
            .into_iter()
            .map(point)
            .filter(|p| p["rank"] != n)
            .collect();
        let p99 = point(990);
        for shape in ["random_read_4k.qd1", "random_write_4k.qd1"] {
            let counts = &mut m.context.get_mut("io_counts").unwrap()[shape];
            counts["tail_observations"] = json!(vec![
                json!({
                    "p99_ms":p99["value_ms"],"less":p99["less"],"equal":p99["equal"],
                    "sum_ms":values.iter().sum::<f64>(), "quantiles":extra,
                });
                5
            ]);
        }
        for metric in &mut m.metrics {
            if metric.key.ends_with(".p99") {
                *metric = constant(
                    &metric.key,
                    "ms",
                    p99["value_ms"].as_f64().unwrap(),
                    100.0,
                    false,
                );
            }
        }
        m
    }

    #[test]
    fn extra_storage_quantiles_must_describe_one_ordered_sample_per_repetition() {
        for n in [19, 20, 99, 100, 199, 200, 999, 1000, 1001] {
            let m = quantile_fixture(n);
            assert_eq!(
                inspect(&m).unwrap().sampled_metrics,
                if n < 100 { 8 } else { 10 }
            );
        }
        let m = quantile_fixture(1000);
        for (pointer, wrong) in [
            ("/quantiles", json!([])),
            ("/quantiles/0/permille", json!(501)),
            ("/quantiles/0/less", json!(500)),
            ("/quantiles/0/equal", json!(u64::MAX)),
            ("/quantiles/1/value_ms", json!(0.02)),
            ("/quantiles/1/less", json!(799)),
            ("/quantiles/1/rank", json!(951)),
            ("/quantiles/2/value_ms", json!(0.05)),
            ("/quantiles/2/rank", json!(1000)),
            ("/sum_ms", json!(50.0)),
        ] {
            let mut bad = m.clone();
            let record = &mut bad.context.get_mut("io_counts").unwrap()["random_write_4k.qd1"]
                ["tail_observations"][3];
            *record.pointer_mut(pointer).unwrap() = wrong;
            assert_eq!(
                inspect(&bad).unwrap_err().field,
                "context.io_counts",
                "{pointer}"
            );
        }
        let mut thin = quantile_fixture(999);
        let q = &mut thin.context.get_mut("io_counts").unwrap()["random_read_4k.qd1"]
            ["tail_observations"][0]["quantiles"];
        q.as_array_mut().unwrap().push(json!({
            "permille":999,"rank":999,"less":998,"equal":1,"value_ms":0.08
        }));
        assert_eq!(inspect(&thin).unwrap_err().field, "context.io_counts");
    }

    #[test]
    fn storage_requires_a_size_the_planner_can_select_and_admit() {
        for (mib, valid) in [
            (64, false),
            (291, false),
            (292, true),
            (2048, true),
            (2049, false),
        ] {
            let mut m = storage_fixture(100);
            let bytes = (mib as u64) << 20;
            let plan = m.context.get_mut("plan").unwrap();
            plan["fixture_bytes"] = json!(bytes);
            plan["constrained_by_free_space"] = json!(mib < 2048);
            for key in ["logical_write_limit_bytes", "logical_write_bytes"] {
                let adjusted = m.context[key].as_u64().unwrap() - (512 << 20) + bytes;
                m.context.insert(key.into(), json!(adjusted));
            }
            if valid {
                inspect(&m).unwrap();
            } else {
                rejected_after_signing(m, "context.plan");
            }
        }
    }

    #[test]
    fn storage_duration_accounts_for_calibration_and_clipped_probes() {
        let mut m = storage_fixture(100);
        // 4,800 ms of repetitions plus six single probes of at least
        // 200/1.5 ms, and two series with growth 16 -> 64 and final count 100.
        m.duration_ms = 5_880.0;
        inspect(&m).unwrap();
        m.duration_ms = 5_879.0;
        rejected_after_signing(m.clone(), "duration_ms");

        // The repetition limit alone still needs a trusted final probe.
        let key = "sequential_read.qd1";
        m.metrics[0] = constant(key, "MiB/s", 20_480.0, 100.0, true);
        m.context.get_mut("calibration").unwrap()["sequential_read.qd1.operations"] = json!(2048);
        let counts = &mut m.context.get_mut("io_counts").unwrap()[key];
        counts["operations_per_repetition"] = json!(2048);
        counts["budget_limited"] = json!(true);
        counts["probe_count"] = json!(4);
        counts["probe_batches"] = json!([1, 16, 256, 512]);
        counts["probe_operations"] = json!(785);
        counts["operations_all_phases"] = json!(64 + 785 + 6 * 2048);
        m.duration_ms = 5_750.0;
        assert_eq!(inspect(&m).unwrap_err().field, "duration_ms");

        // Exhausting the probe allowance forces extrapolation, even at 0 ms.
        let counts = &mut m.context.get_mut("io_counts").unwrap()[key];
        counts["probe_batches"] = json!([1, 16, 256, 1775]);
        counts["probe_operations"] = json!(2048);
        counts["operations_all_phases"] = json!(64 + 2048 + 6 * 2048);
        inspect(&m).unwrap();
    }

    #[test]
    fn storage_tail_groups_must_leave_room_for_strict_inequalities() {
        for (equal, sum, valid) in [
            (2, 75.0, false),
            (2, 74.999_902, true),
            (1, 1.5, false),
            (1, 1.500_001, true),
        ] {
            let mut m = storage_fixture(100);
            let tail = &mut m.context.get_mut("io_counts").unwrap()["random_read_4k.qd1"]
                ["tail_observations"][0];
            tail["equal"] = json!(equal);
            tail["sum_ms"] = json!(sum);
            assert_eq!(inspect(&m).is_ok(), valid, "equal={equal}, sum={sum}");
        }
    }

    #[test]
    fn broad_variation_requires_the_primary_metrics_own_warning() {
        for mut m in [storage_fixture(100), quantile_fixture(100), web_fixture()] {
            let web = m.module.id.as_str() == "web.static";
            let metric = &mut m.metrics[0];
            let key = metric.key.clone();
            let values = if web {
                [2960., 3280., 4000., 4720., 5040.]
            } else {
                [7.4, 8.2, 10., 11.8, 12.6]
            };
            for (i, (s, value)) in metric.samples[1..].iter_mut().zip(values).enumerate() {
                s.value = value;
                if web {
                    m.context["capacity_attempts"][&key][i + 1]["completed"] =
                        json!((value / 2.0) as u64);
                } else {
                    s.duration_ms = 1000.0 / value;
                }
            }
            metric.summary = summarize(&values).unwrap();
            assert_eq!(metric.value, metric.summary.median);
            assert!(metric.summary.is_unstable(0.20));
            assert!(!metric.summary.is_unstable(0.25));
            assert_eq!(inspect(&m).unwrap_err().field, "warnings");
            warn(&mut m, Some("other"), WarningCode::HighVariance);
            assert_eq!(inspect(&m).unwrap_err().field, "warnings");
            warn(&mut m, Some(&key), WarningCode::HighVariance);
            inspect(&m).unwrap();
        }
    }

    fn tied_read_ranks(value: f64) -> ModuleResult {
        let key = "latency_read_4k.p99";
        let mut m = quantile_fixture(100);
        let rows = &mut m.context["io_counts"]["random_read_4k.qd1"]["tail_observations"];
        for row in rows.as_array_mut().unwrap() {
            row["p99_ms"] = json!(value);
            row["less"] = json!(0);
            row["equal"] = json!(100);
            row["sum_ms"] = json!(value * 100.0);
            for q in row["quantiles"].as_array_mut().unwrap() {
                q["value_ms"] = json!(value);
                q["less"] = json!(0);
                q["equal"] = json!(100);
            }
        }
        *m.metrics
            .iter_mut()
            .find(|metric| metric.key == key)
            .unwrap() = constant(key, "ms", value, 100.0, false);
        m
    }

    #[test]
    fn unresolved_storage_ranks_require_withholding_and_a_specific_warning() {
        let key = "latency_read_4k.p99";
        let mut m = tied_read_ranks(0.0);
        assert_eq!(inspect(&m).unwrap_err().field, "samples");
        m.metrics.retain(|k| k.key != key);
        assert_eq!(inspect(&m).unwrap_err().field, "samples");
        warn(&mut m, Some("other"), WarningCode::ValidationFailed);
        assert_eq!(inspect(&m).unwrap_err().field, "samples");
        warn(&mut m, Some(key), WarningCode::ValidationFailed);
        assert_eq!(inspect(&m).unwrap().sampled_metrics, 9);
        let mut b = quick_bundle(m);
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let checked = crate::verify_offline(&b);
        assert_eq!(checked.recomputation_matched, Some(true));
        assert_eq!(checked.evidence.unwrap().unresolved_storage_tails, 1);
        assert_eq!(checked.evidence.unwrap().undersampled_storage_tails, 0);
        assert_eq!(
            inspect(&tied_read_ranks(0.000_001))
                .unwrap()
                .sampled_metrics,
            10
        );
    }

    #[test]
    fn unresolved_storage_ranks_are_retained_but_cannot_qualify_a_comparison() {
        let key = "latency_read_4k.p99";
        let mut m = tied_read_ranks(0.0);
        m.module.version = "3.1.0".into();
        m.context.insert("workload_version".into(), json!("3.1.0"));
        let mut b = quick_bundle(m);
        bind_cycles(&mut b);
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        assert!(b
            .scores
            .unreferenced_metrics
            .contains(&format!("storage.mixed/{key}")));
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let verified = crate::verify_offline(&b);
        assert_eq!(verified.signature_valid, Some(true));
        assert_eq!(verified.recomputation_matched, Some(true));
        let counts = verified.evidence.unwrap();
        assert_eq!(counts.unresolved_storage_tails, 1);
        assert!(!counts.comparison_facts_checked());
        assert!(verified.verdict.reasons.iter().any(|reason|
            matches!(reason, darcbench_protocol::VerdictReason::ModuleDegraded { reason, .. }
                if reason.contains("timer resolution"))));
        let report = crate::performance_diagnostics(&b);
        let read = &report.cycles[0].storage_tails[0];
        assert!(read.published && read.p99_ms.is_none());
        assert!(read.p50_ms.is_none() && read.p95_ms.is_none());
        assert!(report.cycles[0].storage_tails[1].p99_ms.is_some());
        assert!(crate::html::render(&b).contains("below timer resolution"));
    }

    #[test]
    fn only_public_storage_filesystem_names_can_be_signed() {
        for fs in ["TMPFS", "tmpfs ", "fuse.private", "unknown ", "ext42", ""] {
            let mut m = quantile_fixture(100);
            m.context.insert("filesystem".into(), json!(fs));
            warn(&mut m, None, WarningCode::ValidationFailed);
            assert_eq!(inspect(&m).unwrap_err().field, "context.plan", "{fs}");
        }
    }

    #[test]
    fn storage_requires_degradation_on_memory_filesystems() {
        for fs in ["tmpfs", "ramfs", "hugetlbfs", "unknown"] {
            let mut m = storage_fixture(100);
            m.context.insert("filesystem".into(), json!(fs));
            assert_eq!(inspect(&m).unwrap_err().field, "context.plan");
            warn(&mut m, None, WarningCode::ValidationFailed);
            inspect(&m).unwrap();
        }
    }

    #[test]
    fn storage_replays_counts_tails_and_byte_envelope() {
        let m = storage_fixture(100);
        assert_eq!(inspect(&m).unwrap().sampled_metrics, 10);
        for (pointer, value) in [
            ("/random_mixed_4k.qd16/measured_write_counts/0", json!(2)),
            ("/random_mixed_4k.qd16/writes_all_phases", json!(49)),
            ("/sequential_read.qd1/writes_all_phases", json!(1)),
            ("/sequential_write.qd1/logical_write_bytes", json!(0)),
            ("/latency_fsync.mean/operations_all_phases", json!(1)),
            ("/random_read_4k.qd1/tail_observations/2/less", json!(99)),
            (
                "/random_read_4k.qd1/tail_observations/0/sum_ms",
                json!(101.0),
            ),
            ("/random_write_4k.qd1/p99_rank", json!(100)),
            ("/random_write_4k.qd16/probe_batches/0", json!(u64::MAX)),
            ("/random_read_4k.qd16/budget_limited", json!(true)),
        ] {
            let mut bad = m.clone();
            *bad.context
                .get_mut("io_counts")
                .unwrap()
                .pointer_mut(pointer)
                .unwrap() = value;
            assert!(inspect(&bad).is_err(), "{pointer}");
        }
        for key in ["logical_write_limit_bytes", "logical_write_bytes"] {
            let mut bad = m.clone();
            bad.context.insert(key.into(), json!(u64::MAX));
            assert!(inspect(&bad).is_err());
        }
        for i in 0..m.metrics.len() {
            let mut bad = m.clone();
            bad.metrics[i].samples[0].duration_ms += 1.0;
            assert!(inspect(&bad).is_err(), "{}", bad.metrics[i].key);
        }
    }

    #[test]
    fn storage_requires_a_real_timer_tick_even_for_the_warmup() {
        let mut m = storage_fixture(100);
        for (duration, valid) in [
            (1e-6 * (1.0 - f64::EPSILON), true),
            (f64::EPSILON * 1000.0, false),
        ] {
            let sample = &mut m.metrics[0].samples[0];
            sample.duration_ms = duration;
            sample.value = 1000.0 / duration;
            assert_eq!(inspect(&m).is_ok(), valid);
        }
    }

    #[test]
    fn storage_withholds_thin_tails_and_requires_buffered_io_warning() {
        let mut m = storage_fixture(99);
        assert_eq!(inspect(&m).unwrap().sampled_metrics, 8);
        m.context.get_mut("plan").unwrap()["direct_io"] = json!(false);
        assert!(inspect(&m).is_err());
        warn(&mut m, None, WarningCode::ValidationFailed);
        inspect(&m).unwrap();
        m.metrics
            .push(constant("latency_read_4k.p99", "ms", 0.75, 100.0, false));
        assert!(inspect(&m).is_err());
    }

    #[test]
    fn storage_retention_is_inverted_for_write_and_sync_pairs() {
        let mut m = storage_fixture(100);
        let metric = m
            .metrics
            .iter_mut()
            .find(|s| s.key == "latency_fsync.mean")
            .unwrap();
        metric.samples[5].value = 200.0;
        metric.samples[5].duration_ms = 200.0;
        metric.summary = summarize(&[100., 100., 100., 100., 200.]).unwrap();
        metric.outliers = darcbench_protocol::stats::metric_outlier_indices(&metric.samples, 3.5);
        warn(
            &mut m,
            Some("latency_fsync.mean"),
            WarningCode::ValidationFailed,
        );
        m.context.get_mut("short_run_retention_ratio").unwrap()["latency_fsync.mean"] = json!(2.0);
        assert!(inspect(&m).is_err());
        m.context.get_mut("short_run_retention_ratio").unwrap()["latency_fsync.mean"] = json!(0.5);
        inspect(&m).unwrap();
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use darcbench_protocol::{stats::summarize, ModuleId};

    fn check(
        modules: &[ModuleResult],
        model: Option<&ScoringModel>,
    ) -> Result<EvidenceCounts, InconsistentMetric> {
        super::check(modules, model, Profile::Quick, None, None)
    }

    fn module(id: &str, key: &str) -> ModuleResult {
        let bundle: crate::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        let mut module = bundle
            .modules
            .into_iter()
            .find(|m| m.module.id.as_str() == id)
            .unwrap();
        module.metrics.retain(|metric| metric.key == key);
        assert_eq!(module.metrics.len(), 1);
        module
    }

    const CORPUS: [&str; 6] = [
        include_str!("../../../corpus/2026-08/run_091150b5bd82f17a78f8b500771d65c8.json"),
        include_str!("../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json"),
        include_str!("../../../corpus/2026-08/run_74bbe75ac71300e484bfb5516d334761.json"),
        include_str!("../../../corpus/2026-08/run_80a1e5d06694a48bf4f64fa406993fd6.json"),
        include_str!("../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"),
        include_str!("../../../corpus/2026-08/run_f63fb2c08a39402f8b0cafd8c24491b9.json"),
    ];

    #[test]
    fn all_six_signed_cpu_records_reproduce_their_work_including_warmups() {
        let mut samples = 0;
        for json in CORPUS {
            let bundle: crate::Bundle = serde_json::from_str(json).unwrap();
            bundle.verify_signature().unwrap();
            let module = bundle
                .modules
                .iter()
                .find(|m| m.module.id.as_str() == "cpu.mixed")
                .unwrap();
            assert_eq!(module.module.version, "1.0.1");
            check_cpu_work(module, 0).unwrap();
            samples += module
                .metrics
                .iter()
                .map(|m| m.samples.len())
                .sum::<usize>();
        }
        assert_eq!(samples, 600);
    }

    // Build an unsigned, in-memory fixture with real durations and work counts.
    // The historical samples predate phase-local numbering and sampling metadata.
    pub(super) fn frozen_fixture(id: &str) -> ModuleResult {
        use serde_json::json;
        let mut m = quick_fixture(id);
        m.context.insert("threads_fixed".into(), json!(true));
        m.module.version = if id == "cpu.mixed" { "1.1.2" } else { "3.0.1" }.into();
        m.context
            .insert("workload_version".into(), json!(m.module.version));
        if id == "memory.bandwidth" {
            let b = super::io_tests::quick_bundle(m.clone());
            let free = b.environment.memory.available_bytes;
            m.context["plan"]["budget_bytes"] = json!((free - (free / 16).min(32 << 20)) / 4);
        }
        m
    }

    #[test]
    fn frozen_workers_match_the_signed_cpu_inventory_and_its_upper_bounds() {
        use super::io_tests::quick_bundle;
        for id in ["cpu.mixed", "memory.bandwidth"] {
            let original = quick_bundle(frozen_fixture(id));
            check_bundle(&original, None).unwrap();
            for field in ["threads", "quota", "affinity", "fixed", "target"] {
                let mut b = original.clone();
                let cpu = &mut b.environment.cpu;
                match field {
                    "threads" => cpu.logical_cpus += 1,
                    "quota" => b.environment.platform.cgroup_cpu_limit = Some(1.25),
                    "affinity" => {
                        cpu.affinity_cpu_ids = Some(vec![2]);
                        cpu.affinity_cpu_count = Some(1);
                    }
                    "fixed" => b.modules[0].context["threads_fixed"] = false.into(),
                    _ => b.modules[0].context["build_target"] = "other-linux".into(),
                }
                b.run.environment_digest = b.environment.performance_digest();
                assert!(check_bundle(&b, None).is_err(), "{id} {field}");
            }
        }
    }

    #[test]
    fn successful_endurance_means_allocation_was_observable_even_for_storage_only() {
        use super::io_tests::{quantile_fixture, quick_bundle};
        for m in [
            frozen_fixture("cpu.mixed"),
            frozen_fixture("memory.bandwidth"),
            quantile_fixture(1000),
        ] {
            let mut b = quick_bundle(m);
            b.run.workload_profile = Some(Profile::Endurance);
            b.run.cycle_target_minutes = Some(2);
            let mut second = b.modules[0].clone();
            second.cycle = 1;
            b.modules.push(second);
            b.telemetry.cycle_windows = (0..2)
                .map(|cycle| crate::bundle::CycleWindow {
                    cycle,
                    start: 0,
                    end: 0,
                })
                .collect();
            b.run.duration_ms = b
                .modules
                .iter()
                .map(|m| m.duration_ms.ceil() as u64)
                .sum::<u64>()
                .max(120_000);
            b.environment.cpu.affinity_cpu_ids = Some((0..8).collect());
            b.environment.cpu.affinity_cpu_count = Some(8);
            b.run.environment_digest = b.environment.performance_digest();
            check_bundle(&b, None).unwrap();
            for field in ["mask", "quota", "placement", "count"] {
                let mut mutated = b.clone();
                let inv = &mut mutated.environment;
                match field {
                    "mask" => {
                        inv.cpu.affinity_cpu_ids = None;
                        inv.cpu.affinity_cpu_count = None;
                    }
                    "quota" => inv.gaps.push(darcbench_inventory::Gap {
                        field: "platform.cgroup_cpu_limit".into(),
                        reason: "permission denied".into(),
                    }),
                    "placement" => inv.cpu.affinity_cpu_ids = Some(vec![3; 8]),
                    _ => inv.cpu.affinity_cpu_count = Some(9),
                }
                mutated.run.environment_digest = inv.performance_digest();
                assert!(
                    check_bundle(&mutated, None).is_err(),
                    "{} {field}",
                    b.modules[0].module.id
                );
            }
        }
    }

    #[test]
    fn signed_cpu_budgets_reconstruct_the_tightest_visible_rate() {
        use super::io_tests::quick_bundle;
        use darcbench_inventory::cpu::CpuBudget;
        let mut b = quick_bundle(frozen_fixture("cpu.mixed"));
        let cap = CpuBudget {
            quota_us: 800_000,
            period_us: 100_000,
            burst_us: Some(0),
        };
        let parent = CpuBudget {
            quota_us: 900_000,
            ..cap
        };
        b.environment.platform.cgroup_cpu_limit = Some(8.0);
        b.environment.platform.cgroup_cpu_budgets = Some(vec![cap, parent]);
        b.run.environment_digest = b.environment.performance_digest();
        check_bundle(&b, None).unwrap();
        for invalid in [
            vec![],
            vec![parent],
            vec![
                cap,
                CpuBudget {
                    period_us: 0,
                    ..parent
                },
            ],
            vec![
                cap,
                CpuBudget {
                    burst_us: Some(900_001),
                    ..parent
                },
            ],
            vec![
                cap,
                CpuBudget {
                    quota_us: 799_999,
                    ..parent
                },
            ],
        ] {
            b.environment.platform.cgroup_cpu_budgets = Some(invalid);
            b.run.environment_digest = b.environment.performance_digest();
            assert_eq!(
                check_bundle(&b, None).unwrap_err().field,
                "environment.platform.cgroup_cpu_budgets"
            );
        }
    }

    #[test]
    fn aarch64_default_features_only_prove_hardware_availability() {
        use super::io_tests::quick_bundle;
        let mut b = quick_bundle(frozen_fixture("cpu.mixed"));
        b.environment.platform.architecture = "aarch64".into();
        b.run.environment_digest = b.environment.performance_digest();
        b.meta.build_target = "aarch64-unknown-linux-musl".into();
        b.modules[0].context["build_target"] = "aarch64-linux".into();
        b.modules[0].context["isa_dispatch"] = serde_json::json!({
            "sha2": true, "sha256_acceleration_eligible": false
        });
        check_bundle(&b, None).unwrap();
        b.modules[0].context["isa_dispatch"]["sha256_acceleration_eligible"] = true.into();
        assert_eq!(
            check_bundle(&b, None).unwrap_err().field,
            "context.isa_dispatch"
        );
    }

    #[test]
    fn fixed_workloads_require_room_for_every_uncapped_calibration() {
        for (id, suffix, n) in [
            ("cpu.mixed", "iterations", 10),
            ("memory.bandwidth", "passes", 13),
        ] {
            let mut m = frozen_fixture(id);
            let sampled_ms: f64 = m
                .metrics
                .iter()
                .flat_map(|x| &x.samples)
                .map(|s| s.duration_ms)
                .sum();
            let check =
                |m: &ModuleResult| check_sampling(m, 0, Profile::Quick, Some(Profile::Quick));
            m.duration_ms = sampled_ms + f64::from(n) * 50.0;
            check(&m).unwrap();
            m.duration_ms -= 0.001;
            assert_eq!(check(&m).unwrap_err().field, "duration_ms", "{id}");
            m.duration_ms = sampled_ms;
            assert_eq!(check(&m).unwrap_err().field, "duration_ms", "{id}");
            // The last probe can hit the work ceiling before reaching T/4.
            let calibration = m
                .context
                .get_mut("calibration")
                .unwrap()
                .as_object_mut()
                .unwrap();
            for key in m.metrics.iter().map(|m| format!("{}.{suffix}", m.key)) {
                calibration.insert(key, serde_json::json!(1 << 24));
            }
            check(&m).unwrap();
        }
    }

    #[test]
    fn constrained_memory_uses_the_tightest_observed_headroom() {
        use super::io_tests::quick_bundle;
        let mut b = quick_bundle(frozen_fixture("memory.bandwidth"));
        let size = 512_u64 << 20;
        let expected = (size - (32 << 20)) / 4;
        b.environment.platform.cgroup_mem_limit_bytes = Some(size * 4);
        b.environment.platform.cgroup_mem_available_bytes = Some(size).into();
        b.run.environment_digest = b.environment.performance_digest();
        assert_eq!(check_bundle(&b, None).unwrap_err().field, "context.plan");
        b.modules[0].context["plan"]["budget_bytes"] = expected.into();
        check_bundle(&b, None).unwrap();
        for limit in [None, Some(64 << 20), Some(size - 1)] {
            let mut inconsistent = b.clone();
            inconsistent.environment.platform.cgroup_mem_limit_bytes = limit;
            inconsistent.run.environment_digest = inconsistent.environment.performance_digest();
            assert_eq!(
                check_bundle(&inconsistent, None).unwrap_err().field,
                "context.plan"
            );
        }
        let mut inconsistent = b.clone();
        inconsistent.environment.memory.total_bytes = size;
        inconsistent.environment.memory.available_bytes = size + 1;
        inconsistent.run.environment_digest = inconsistent.environment.performance_digest();
        assert_eq!(
            check_bundle(&inconsistent, None).unwrap_err().field,
            "context.plan"
        );
        for bad in [expected - 1, expected + 1, 0, u64::MAX] {
            b.modules[0].context["plan"]["budget_bytes"] = bad.into();
            assert_eq!(check_bundle(&b, None).unwrap_err().field, "context.plan");
        }
        b.modules[0].context["plan"]["budget_bytes"] = expected.into();
        b.environment.platform.cgroup_mem_available_bytes = None.into();
        assert_eq!(check_bundle(&b, None).unwrap_err().field, "context.plan");
    }

    #[test]
    fn sha_eligibility_requires_the_entire_recorded_feature_set() {
        use super::io_tests::quick_bundle;
        for feature in ["sha", "sse2", "ssse3", "sse4.1"] {
            let mut b = quick_bundle(frozen_fixture("cpu.mixed"));
            b.modules[0].context["isa_dispatch"][feature] = false.into();
            assert_eq!(
                check_bundle(&b, None).unwrap_err().field,
                "context.isa_dispatch"
            );
            b.modules[0].context["isa_dispatch"]["sha256_acceleration_eligible"] = false.into();
            check_bundle(&b, None).unwrap();
        }
    }

    pub(super) fn quick_fixture(id: &str) -> ModuleResult {
        use serde_json::json;
        let bundle: crate::Bundle = serde_json::from_str(CORPUS[1]).unwrap();
        let mut m = bundle
            .modules
            .into_iter()
            .find(|m| m.module.id.as_str() == id)
            .unwrap();
        for metric in &mut m.metrics {
            for s in &mut metric.samples {
                if !s.warmup {
                    s.rep -= 1;
                }
            }
            metric.outliers =
                darcbench_protocol::stats::metric_outlier_indices(&metric.samples, 3.5);
        }
        // Re-summarise the historical samples under the current contract.
        for metric in &mut m.metrics {
            let measured: Vec<_> = metric
                .samples
                .iter()
                .filter(|s| !s.warmup)
                .map(|s| s.value)
                .collect();
            metric.summary = summarize(&measured).unwrap();
        }
        let ctx = &mut m.context;
        if id == "cpu.mixed" {
            m.module.version = "1.1.1".into();
            ctx.insert(
                "isa_dispatch".into(),
                json!({
                    "sha": true, "sse2": true, "ssse3": true, "sse4.1": true,
                    "aes": true, "avx2": true, "avx512f": false, "vaes": false,
                    "pclmulqdq": true, "bmi2": true, "sha256_acceleration_eligible": true
                }),
            );
            ctx.insert(
                "timing".into(),
                json!("wall_clock_including_worker_launch_and_join"),
            );
        } else {
            m.module.version = "3.0.0".into();
            ctx.insert(
                "timing".into(),
                json!("earliest_worker_start_to_latest_worker_end"),
            );
            ctx.insert("seed".into(), json!(0x0DA2_C8E0_C4A1_5EEDu64.to_string()));
            ctx.insert("worker_seed_step".into(), json!(0x9E37_79B9u64));
            ctx.insert("latency_steps_per_pass".into(), json!(65_536));
            ctx["plan"]["l2_bytes"] = json!(262_144);
            ctx["plan"]["l2_assumed"] = json!(false);
            ctx["plan"]["first_touch"] =
                json!("single_coordinator_multi_parallel_unpinned_workers");
        }
        ctx.insert("workload_version".into(), json!(m.module.version));
        ctx.insert("target_rep_ms".into(), json!(200));
        ctx.insert(
            "sampling".into(),
            json!({
                "base_reps":5, "max_reps":5, "stability_bound":null, "extended":{}
            }),
        );
        m
    }

    fn use_early_cpu_indices(m: &mut ModuleResult) {
        for metric in &mut m.metrics {
            let warmups = metric.samples.iter().take_while(|s| s.warmup).count();
            for (i, sample) in metric.samples.iter_mut().enumerate() {
                sample.rep = i as u32;
            }
            for index in &mut metric.outliers {
                *index -= warmups;
            }
        }
    }

    #[test]
    fn cpu_110_accepts_both_signed_index_conventions_but_never_a_mixture() {
        let mut fixed = quick_fixture("cpu.mixed");
        fixed.module.version = "1.1.0".into();
        fixed
            .context
            .insert("workload_version".into(), "1.1.0".into());
        fixed.context.remove("timing");
        fixed.context.remove("target_rep_ms");
        let mut early = fixed.clone();
        use_early_cpu_indices(&mut early);
        assert_eq!(early.metrics[0].outliers, [4]);
        assert_eq!(fixed.metrics[0].outliers, [5]);

        let key = crate::AgentKey::generate().unwrap();
        let inspect = |module: &ModuleResult| {
            let mut bundle: crate::Bundle = serde_json::from_str(CORPUS[1]).unwrap();
            bundle.run.profile = Profile::Custom;
            bundle.run.modules = vec![module.module.clone()];
            bundle.modules = vec![module.clone()];
            bundle.sign(&key).unwrap();
            bundle.verify_signature().unwrap();
            check_bundle(&bundle, None)
        };
        for module in [&fixed, &early] {
            let counts = inspect(module).unwrap();
            assert_eq!(counts.sampled_metrics, 10);
            assert_eq!(counts.missing_comparability_records, 1);
        }

        let mut mixed = early.clone();
        mixed.metrics[1] = fixed.metrics[1].clone();
        assert_eq!(inspect(&mixed).unwrap_err().field, "samples");
        mixed = early.clone();
        mixed.metrics[0].outliers = fixed.metrics[0].outliers.clone();
        assert_eq!(inspect(&mixed).unwrap_err().field, "outliers");
        assert!(check_sampling(&early, 0, Profile::Custom, Some(Profile::Quick)).is_err());
        let mut current = quick_fixture("cpu.mixed");
        use_early_cpu_indices(&mut current);
        assert!(check_sampling(&current, 0, Profile::Quick, None).is_err());
    }

    #[test]
    fn memory_cache_flags_and_peak_follow_the_measured_plan() {
        use serde_json::json;
        let inspect = |m: &ModuleResult| check(std::slice::from_ref(m), None);
        let original = quick_fixture("memory.bandwidth");
        inspect(&original).unwrap();
        for (key, value) in [
            ("single_contaminated", json!(true)),
            ("multi_contaminated", json!(true)),
            ("l2_bytes", json!(0)),
            ("llc_bytes", json!(u64::MAX)),
            ("llc_multiple", json!(3)),
            ("l2_multiple", json!(2)),
            ("first_touch", json!("interleaved")),
            ("peak_alloc_bytes", json!(0)),
            ("memory_budget_fraction", json!(0.5)),
        ] {
            let mut m = original.clone();
            m.context["plan"][key] = value;
            assert_eq!(inspect(&m).unwrap_err().field, "context.plan", "{key}");
        }
        let mut m = original;
        m.context.insert("cache_cliff".into(), json!(1.0));
        assert_eq!(inspect(&m).unwrap_err().field, "context.cache_cliff");
    }

    #[test]
    fn assumed_caches_and_contamination_require_their_own_warnings() {
        use super::io_tests::warn;
        use darcbench_protocol::metrics::WarningCode;
        use serde_json::json;
        let inspect = |m: &ModuleResult| check(std::slice::from_ref(m), None);
        let mut m = quick_fixture("memory.bandwidth");
        m.context["plan"]["l2_assumed"] = json!(true);
        assert_eq!(inspect(&m).unwrap_err().field, "warnings");
        warn(
            &mut m,
            Some("cache_read.single"),
            WarningCode::ValidationFailed,
        );
        assert_eq!(inspect(&m).unwrap_err().field, "warnings");
        warn(&mut m, None, WarningCode::ValidationFailed);
        inspect(&m).unwrap();
        m.context["plan"]["llc_bytes"] = json!(32 << 20);
        m.context["plan"]["llc_assumed"] = json!(true);
        m.context["plan"]["single_contaminated"] = json!(true);
        m.context["plan"]["multi_contaminated"] = json!(true);
        assert_eq!(inspect(&m).unwrap_err().field, "warnings");
        warn(&mut m, None, WarningCode::MemoryPressure);
        assert_eq!(inspect(&m).unwrap_err().field, "warnings");
        warn(&mut m, None, WarningCode::MemoryPressure);
        inspect(&m).unwrap();
    }

    #[test]
    fn the_memory_plan_must_use_the_signed_cache_and_numa_observations() {
        use super::io_tests::quick_bundle;
        let mut b = quick_bundle(quick_fixture("memory.bandwidth"));
        check_bundle(&b, None).unwrap();
        b.environment.cpu.numa_nodes = Some(2);
        b.run.environment_digest = b.environment.performance_digest();
        assert_eq!(
            check_bundle(&b, None).unwrap_err().field,
            "context.numa_nodes"
        );
        b.environment.cpu.numa_nodes = Some(1);
        b.environment.cpu.caches.retain(|cache| cache.level != "L2");
        b.run.environment_digest = b.environment.performance_digest();
        assert_eq!(check_bundle(&b, None).unwrap_err().field, "context.plan");
    }

    #[test]
    fn reject_inconsistent_cpu_and_memory_work_even_if_medians_are_unchanged() {
        use serde_json::json;
        let inspect = |m: &ModuleResult| check(std::slice::from_ref(m), None);
        for id in ["cpu.mixed", "memory.bandwidth"] {
            let fixture = quick_fixture(id);
            inspect(&fixture).unwrap();
            for i in 0..fixture.metrics.len() {
                let mut bad = fixture.clone();
                bad.metrics[i].samples[0].duration_ms *= 0.9;
                let issue = inspect(&bad).unwrap_err();
                assert_eq!(issue.field, "samples");
                assert_eq!(issue.metric_index, i);
            }
            let mut bad = fixture.clone();
            bad.metrics[0].samples[1].rep += 1;
            assert_eq!(inspect(&bad).unwrap_err().field, "samples");
            let mut bad = fixture.clone();
            bad.metrics[0].samples[1].duration_ms = 0.0;
            assert_eq!(inspect(&bad).unwrap_err().field, "samples");
            let mut bad = fixture.clone();
            bad.duration_ms = 1.0;
            assert_eq!(inspect(&bad).unwrap_err().field, "duration_ms");
            let mut bad = fixture.clone();
            *bad.context
                .get_mut("calibration")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap() = json!((1 << 24) + 1);
            assert_eq!(inspect(&bad).unwrap_err().field, "context.calibration");
            let mut bad = fixture.clone();
            bad.context.insert("threads".into(), json!(0));
            assert_eq!(inspect(&bad).unwrap_err().field, "context.threads");
            let mut bad = fixture.clone();
            bad.metrics.pop();
            assert_eq!(inspect(&bad).unwrap_err().field, "metrics");
            let mut bad = fixture;
            if id == "cpu.mixed" {
                bad.context.insert("scaling_efficiency".into(), json!(0.0));
                assert_eq!(
                    inspect(&bad).unwrap_err().field,
                    "context.scaling_efficiency"
                );
            } else {
                bad.context
                    .insert("diagnostic".into(), json!({"threads":1}));
                assert_eq!(inspect(&bad).unwrap_err().field, "context.diagnostic");
                bad.context.remove("diagnostic");
                bad.context.get_mut("plan").unwrap()["cache_bytes"] = json!(1);
                assert_eq!(inspect(&bad).unwrap_err().field, "context.plan");
            }
        }
    }

    #[test]
    fn signed_workload_plans_enforce_order_membership_and_duration() {
        use crate::evidence::io_tests::endurance_bundle;
        use darcbench_protocol::ModuleRef;
        let mut b = endurance_bundle(2);
        check_plan(&b).unwrap();
        let mut tampered = b.clone();
        tampered.run.modules.swap(0, 1);
        tampered.scores =
            ScoringModel::current().score_run(tampered.run.profile, &tampered.modules);
        tampered
            .sign(&crate::AgentKey::generate().unwrap())
            .unwrap();
        let rejected = crate::verify_offline(&tampered);
        assert_eq!(rejected.signature_valid, Some(true));
        assert_eq!(rejected.evidence.unwrap_err().field, "module.id");
        tampered = b.clone();
        tampered.modules.swap(3, 4);
        assert_eq!(check_plan(&tampered).unwrap_err().module_index, 3);
        for minutes in [None, Some(0), Some(1), Some(1441)] {
            b.run.cycle_target_minutes = minutes;
            assert_eq!(
                check_plan(&b).unwrap_err().field,
                "run.cycle_target_minutes"
            );
        }
        b.run.cycle_target_minutes = Some(1440);
        assert_eq!(check_plan(&b).unwrap_err().field, "run.duration_ms");
        b.run.duration_ms = 57_600_000;
        check_plan(&b).unwrap();
        b.run.modules.rotate_left(1);
        let (passes, remainder) = b.modules.as_chunks_mut::<3>();
        assert!(remainder.is_empty());
        for pass in passes {
            pass.rotate_left(1);
        }
        b.run.profile = Profile::Endurance;
        for minutes in [2, 59, 61, 1440] {
            b.run.cycle_target_minutes = Some(minutes);
            assert_eq!(
                check_plan(&b).unwrap_err().field,
                "run.cycle_target_minutes"
            );
        }
        b.run.cycle_target_minutes = Some(60);
        b.run.duration_ms = 2_399_999;
        assert_eq!(check_plan(&b).unwrap_err().field, "run.duration_ms");
        b.run.duration_ms += 1;
        check_plan(&b).unwrap();
        b.run.workload_profile = None;
        b.run.cycle_target_minutes = None;
        assert_eq!(check_plan(&b).unwrap_err().field, "run.workload_profile");

        b.run.profile = Profile::Standard;
        b.run.workload_profile = Some(Profile::Standard);
        b.modules.truncate(3);
        b.telemetry.cycle_windows.clear();
        for (id, version) in [("network.transfer", "3.0.0"), ("php.runtime", "1.0.1")] {
            let replacement = ModuleRef {
                id: ModuleId::new(id).unwrap(),
                version: version.into(),
            };
            let mut m = b.modules[0].clone();
            m.module = replacement.clone();
            b.run.modules.push(replacement);
            b.modules.push(m);
        }
        // Same five categories, wrong workload for the Web category.
        assert_eq!(check_plan(&b).unwrap_err().field, "run.modules");
        b.run.profile = Profile::Custom;
        check_plan(&b).unwrap();
        b.run.workload_profile = Some(Profile::ReadOnly);
        assert_eq!(check_plan(&b).unwrap_err().field, "run.modules");
        b.run.workload_profile = Some(Profile::Endurance);
        b.run.cycle_target_minutes = Some(2);
        assert_eq!(check_plan(&b).unwrap_err().field, "run.modules");
    }

    #[test]
    fn cpu_and_memory_require_the_right_warning_for_each_short_measurement() {
        use super::io_tests::warn;
        use darcbench_protocol::metrics::WarningCode;
        for id in ["cpu.mixed", "memory.bandwidth"] {
            let mut m = quick_fixture(id);
            let metric = &mut m.metrics[0];
            let key = metric.key.clone();
            let sample = metric
                .samples
                .iter_mut()
                .filter(|s| !s.warmup)
                .max_by(|a, b| a.value.total_cmp(&b.value))
                .unwrap();
            sample.value *= sample.duration_ms / 19.0;
            sample.duration_ms = 19.0;
            let measured: Vec<_> = metric.samples.iter().skip(1).map(|s| s.value).collect();
            metric.summary = summarize(&measured).unwrap();
            metric.outliers =
                darcbench_protocol::stats::metric_outlier_indices(&metric.samples, 3.5);
            assert_eq!(metric.summary.median, metric.value);
            let inspect = |m: &ModuleResult| check(std::slice::from_ref(m), None);
            m.warnings.retain(|w| {
                w.metric_key.as_ref() != Some(&key) || w.code != WarningCode::ValidationFailed
            });
            warn(&mut m, Some("other"), WarningCode::ValidationFailed);
            assert_eq!(inspect(&m).unwrap_err().field, "warnings");
            warn(&mut m, Some(&key), WarningCode::ValidationFailed);
            inspect(&m).unwrap();
            m.status = ModuleStatus::Completed;
            assert_eq!(inspect(&m).unwrap_err().field, "module.status");
        }
    }

    #[test]
    fn adaptive_sampling_requires_exactly_one_extension_only_for_a_wide_initial_batch() {
        use serde_json::json;
        let mut m = quick_fixture("cpu.mixed");
        m.metrics.truncate(1);
        m.context.insert("target_rep_ms".into(), json!(300));
        m.context.insert(
            "sampling".into(),
            json!({
                "base_reps":7, "max_reps":14, "stability_bound":0.15, "extended":{}
            }),
        );
        let inspect =
            |m: &ModuleResult| check_sampling(m, 0, Profile::Custom, Some(Profile::Standard));
        let key = m.metrics[0].key.clone();
        let first = [1., 2., 3., 4., 5., 6., 7.];
        let summary = summarize(&first).unwrap();
        assert!(summary.is_unstable(0.15));
        let fill = |m: &mut ModuleResult, measured: &[f64]| {
            let metric = &mut m.metrics[0];
            metric.summary = summarize(measured).unwrap();
            metric.value = metric.summary.median;
            metric.samples = [4., 4.]
                .iter()
                .chain(measured)
                .enumerate()
                .map(|(i, value)| darcbench_protocol::MetricSample {
                    warmup: i < 2,
                    value: *value,
                    duration_ms: 100.0,
                    rep: (if i < 2 { i } else { i - 2 }) as u32,
                })
                .collect();
            metric.outliers =
                darcbench_protocol::stats::metric_outlier_indices(&metric.samples, 3.5);
        };
        fill(&mut m, &first);
        assert_eq!(inspect(&m).unwrap_err().field, "samples");
        fill(&mut m, &[first, [4.; 7]].concat());
        assert_eq!(inspect(&m).unwrap_err().field, "context.sampling.extended");
        m.context.get_mut("sampling").unwrap()["extended"][&key] = json!({
            "initial_cv": summary.cv,
            "initial_relative_mad": summary.relative_mad(),
            "additional_reps":7
        });
        inspect(&m).unwrap();
        assert!(check_sampling(&m, 0, Profile::Quick, Some(Profile::Standard)).is_err());
        let mut early = m.clone();
        early.module.version = "1.1.0".into();
        use_early_cpu_indices(&mut early);
        check_sampling(&early, 0, Profile::Standard, None).unwrap();
        early.metrics[0].samples[9].rep = 0;
        assert!(check_sampling(&early, 0, Profile::Standard, None).is_err());
        m.context.get_mut("sampling").unwrap()["extended"][&key]["initial_cv"] = json!(0.0);
        assert!(inspect(&m).is_err());
        m.context.get_mut("sampling").unwrap()["extended"] = json!({});
        fill(&mut m, &[4.; 14]);
        assert_eq!(inspect(&m).unwrap_err().field, "samples");
        // CV alone can exceed the bound with a single outlier.
        fill(&mut m, &[4., 4., 4., 4., 4., 4., 100.]);
        inspect(&m).unwrap();

        // A full extension can remain above the workload's 15% bound
        // without reaching the independent 25% validation threshold.
        let wide = [80., 80., 80., 100., 120., 120., 120.];
        let initial = summarize(&wide).unwrap();
        fill(&mut m, &[wide, wide].concat());
        assert!(m.metrics[0].summary.is_unstable(0.15));
        assert!(!m.metrics[0].summary.is_unstable(0.25));
        m.context.get_mut("sampling").unwrap()["extended"][&key] = json!({
            "initial_cv": initial.cv, "initial_relative_mad": initial.relative_mad(), "additional_reps": 7
        });
        use darcbench_protocol::metrics::WarningCode;
        m.warnings.clear();
        m.status = ModuleStatus::Completed;
        assert_eq!(inspect(&m).unwrap_err().field, "warnings");
        super::io_tests::warn(&mut m, Some("other"), WarningCode::HighVariance);
        assert_eq!(inspect(&m).unwrap_err().field, "warnings");
        super::io_tests::warn(&mut m, Some(&key), WarningCode::HighVariance);
        inspect(&m).unwrap();
    }

    #[test]
    fn deep_can_extend_once_and_endurance_stays_at_five_per_cycle() {
        use serde_json::json;
        let mut m = quick_fixture("memory.bandwidth");
        m.cycle = 3;
        super::check(
            std::slice::from_ref(&m),
            None,
            Profile::Custom,
            Some(Profile::Endurance),
            None,
        )
        .unwrap();
        m.context.get_mut("sampling").unwrap()["max_reps"] = json!(10);
        assert!(check_sampling(&m, 0, Profile::Endurance, None).is_err());

        m.metrics.truncate(1);
        let metric = &mut m.metrics[0];
        let first: Vec<_> = (1..=11).map(f64::from).collect();
        let initial = summarize(&first).unwrap();
        metric.samples = (0..25)
            .map(|i| darcbench_protocol::MetricSample {
                warmup: i < 3,
                rep: if i < 3 { i } else { i - 3 },
                value: if (3..14).contains(&i) {
                    f64::from(i - 2)
                } else {
                    6.0
                },
                duration_ms: 80.0,
            })
            .collect();
        metric.outliers = darcbench_protocol::stats::metric_outlier_indices(&metric.samples, 3.5);
        m.context.insert("target_rep_ms".into(), json!(500));
        m.context.insert("sampling".into(), json!({
            "base_reps":11, "max_reps":22, "stability_bound":0.15,
            "extended":{ (&metric.key): {
                "initial_cv":initial.cv, "initial_relative_mad":initial.relative_mad(), "additional_reps":11
            }}
        }));
        check_sampling(&m, 0, Profile::Deep, None).unwrap();
        m.metrics[0].samples.pop();
        assert!(check_sampling(&m, 0, Profile::Deep, None).is_err());
    }

    #[test]
    fn cancelled_modules_do_not_require_an_adaptive_batch_or_completed_plan() {
        let mut m = quick_fixture("cpu.mixed");
        let inspect = |m: &ModuleResult| {
            super::check(std::slice::from_ref(m), None, Profile::Deep, None, None)
        };
        assert!(inspect(&m).is_err());
        m.status = ModuleStatus::Cancelled;
        m.metrics.truncate(1);
        inspect(&m).unwrap();
        m.metrics.clear();
        m.context.clear();
        inspect(&m).unwrap();
        m.status = ModuleStatus::Failed;
        inspect(&m).unwrap();
        m.status = ModuleStatus::Degraded;
        assert!(inspect(&m).is_err());
    }

    #[test]
    fn summary_only_records_cannot_claim_impossible_dispersion_or_bounds() {
        let mut accepted = 0;
        let mut tried = 0;
        let mut originals = 0;
        for json in CORPUS {
            let bundle: crate::Bundle = serde_json::from_str(json).unwrap();
            bundle.verify_signature().unwrap();
            for module in bundle.modules {
                for metric in module.metrics.iter().filter(|k| k.samples.is_empty()) {
                    originals += 1;
                    let mut result = module.clone();
                    result.metrics = vec![metric.clone()];
                    let valid = |m: &ModuleResult| check(std::slice::from_ref(m), None).is_ok();
                    assert!(valid(&result));
                    for mutation in 0..10 {
                        let mut changed = metric.clone();
                        let s = &mut changed.summary;
                        match mutation {
                            0 => s.mean = s.max * 2.0,
                            1 => s.mean = s.min,
                            2 => s.ci95 = Some((s.max, s.min)),
                            3 => s.ci95 = Some((s.min, 2.0 * s.max)),
                            4 => s.cv = Some(0.0),
                            5 => s.mad = Some(-1.0),
                            6 => s.mad = Some(2.0 * s.max),
                            7 => {
                                s.stddev = 0.0;
                                s.cv = Some(0.0);
                            }
                            8 => {
                                s.stddev = s.max - s.min;
                                s.cv = Some(s.stddev / s.mean);
                            }
                            _ => changed.outliers = vec![s.n],
                        }
                        result.metrics[0] = changed;
                        accepted += usize::from(valid(&result));
                        tried += 1;
                    }
                }
            }
        }
        assert_eq!((originals, tried), (27, 270));
        assert_eq!(
            accepted, 0,
            "accepted {accepted} out of {tried} impossible summaries"
        );
    }

    #[test]
    fn ordered_samples_with_ties_and_extreme_scales_pass_summary_checks() {
        use darcbench_protocol::stats::outlier_indices;
        let mut metric = module("storage.mixed", "latency_read_4k.p99")
            .metrics
            .remove(0);
        let mut checked = 0;
        for scale in [1.0e-300, 1.0e-162, 1.0e-10, 1.0, 1.0e150] {
            for n in 2..=22 {
                for a in 0..=n {
                    for b in a..=n {
                        for c in b..=n {
                            let mut samples = vec![scale; n];
                            samples[..a].fill(0.0);
                            samples[a..b].fill(0.1 * scale);
                            samples[b..c].fill(0.7 * scale);
                            metric.summary = summarize(&samples).unwrap();
                            metric.value = metric.summary.median;
                            metric.outliers = outlier_indices(&samples, 3.5);
                            assert!(summary::plausible(&metric), "{:?}", metric.summary);
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 74_725);
    }

    #[test]
    fn a_new_signature_and_a_matching_card_cannot_validate_an_impossible_legacy_mean() {
        let mut b: crate::Bundle = serde_json::from_str(CORPUS[4]).unwrap();
        let metric = b
            .modules
            .iter_mut()
            .find(|m| m.module.id.as_str() == "storage.mixed")
            .unwrap()
            .metrics
            .iter_mut()
            .find(|v| v.key == "latency_read_4k.p99")
            .unwrap();
        assert!(metric.samples.is_empty());
        metric.summary.mean = metric.summary.max * 2.0;
        metric.summary.cv = Some(metric.summary.stddev / metric.summary.mean);
        let model = ScoringModel::for_version(&b.scores.scoring_model).unwrap();
        b.scores = model.score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let checked = crate::verify_offline(&b);
        assert_eq!(checked.signature_valid, Some(true));
        assert_eq!(
            checked.verdict.state,
            darcbench_protocol::ResultState::Invalid
        );
        assert_eq!(checked.evidence.unwrap_err().field, "summary");
    }

    #[test]
    fn summary_only_exceptions_are_bound_to_the_producing_workload() {
        for (id, key, new_version) in [
            ("storage.mixed", "latency_read_4k.p99", "2.0.0"),
            ("network.transfer", "ttfb.mean", "2.1.0"),
            ("web.static", "latency.small_p99", "1.1.0"),
        ] {
            let mut result = module(id, key);
            assert_eq!(
                check(std::slice::from_ref(&result), None)
                    .unwrap()
                    .summary_only_metrics,
                1
            );
            result.module.version = new_version.into();
            assert_eq!(check(&[result], None).unwrap_err().field, "samples");
        }
    }

    #[test]
    fn an_empty_summary_and_a_single_observation_have_different_meanings() {
        let mut result = module("network.transfer", "tcp_connect.jitter");
        let check_one = |result: &ModuleResult| check(std::slice::from_ref(result), None);
        result.metrics[0].summary = summarize(&[0.0]).unwrap();
        result.metrics[0].value = 0.0;
        assert_eq!(check_one(&result).unwrap().summary_only_metrics, 1);
        result.metrics[0].summary.stddev = 10.0;
        assert!(check_one(&result).is_err());
        result.metrics[0].summary.n = 0;
        assert_eq!(check_one(&result).unwrap_err().field, "summary");

        result.module.id = ModuleId::new("database.oltp").unwrap();
        let metric = &mut result.metrics[0];
        metric.key = "read.tps".into();
        metric.value = 100.0;
        metric.summary = summarize(&[100.0]).unwrap();
        metric.summary.cv = None;
        assert_eq!(check_one(&result).unwrap().summary_only_metrics, 1);
        result.metrics[0].summary.cv = Some(0.0);
        assert!(check_one(&result).is_err());
    }

    #[test]
    fn a_measurement_needs_samples_beyond_warmups_or_failed_attempts() {
        let mut result = module("network.transfer", "download.multi");
        for sample in &mut result.metrics[0].samples {
            if !sample.warmup {
                sample.value = 0.0;
            }
        }
        assert_eq!(check(&[result], None).unwrap_err().field, "summary");
    }

    #[test]
    fn one_success_cannot_stand_in_for_a_timed_series() {
        let mut result = module("network.transfer", "download.single");
        let metric = &mut result.metrics[0];
        metric.samples.retain(|sample| !sample.warmup);
        metric.samples.truncate(1);
        metric.value = metric.samples[0].value;
        metric.summary = summarize(&[metric.value]).unwrap();
        assert_eq!(check(&[result], None).unwrap_err().field, "summary");
    }
}
