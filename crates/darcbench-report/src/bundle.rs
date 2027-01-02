//! The result bundle format (`darcbench.bundle/1`).

pub(crate) mod totals;

use darcbench_inventory::Inventory;
use darcbench_protocol::{
    ModuleRef, Profile, ResultState, RunId, RunState, Verdict, BUNDLE_SCHEMA_VERSION,
    PROTOCOL_VERSION,
};
use darcbench_scoring::ScoreCard;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::signing::{AgentKey, Signature, SigningError};

/// Identity of the software that produced a bundle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BundleMeta {
    pub schema: String,
    pub protocol: String,
    pub agent_version: String,
    /// Target triple the agent was built for, e.g.
    /// `x86_64-unknown-linux-musl`. Part of comparability: the same workload
    /// compiled for a different target is not the same workload.
    ///
    /// The **full triple**, from `build.rs`. It used to be built from
    /// `std::env::consts::ARCH` and `OS`, which yields `x86_64-linux` and drops
    /// the libc - so a static musl binary and a glibc one reported the same
    /// string and compared as equals. They are not equals: the two differ in
    /// allocator and in `memcpy`, which is precisely what `cpu.mixed` and
    /// `memory.bandwidth` measure. Static musl is the default download and
    /// building from source gives gnu, so that collision covered the most
    /// common pair of builds there is.
    pub build_target: String,
    /// `release` or `debug`. A debug-built agent must never produce a
    /// comparable score, and validation enforces that.
    pub build_profile: String,
    pub generated_at: darcbench_protocol::Timestamp,
    /// SHA-256 of the agent executable that produced this bundle.
    ///
    /// A reader can compare this claim with a release manifest as described
    /// in [ADR-0008](../../../docs/adr/0008-result-verification.md). Anyone
    /// who controls a signing key can supply a digest of their choosing.
    /// A match provides no proof of which program ran or of its runtime
    /// integrity. See `T-SCORE-FRAUD`.
    ///
    /// `None` when the executable cannot be read, for example when access
    /// to `/proc/self/exe` is restricted.
    ///
    /// Saved-run comparisons require matching executable hashes in addition
    /// to compatible version, target and workload settings. Even linking the
    /// same workload object into two builds can change measured throughput.
    /// Missing or malformed claims leave executable identity unknown. Keep
    /// the original field intact for signature and legacy bundle verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_build_hash: Option<String>,
}

/// SHA-256 of this process's own executable, computed once.
///
/// Once, because it cannot change while the process runs and hashing a
/// ~9 MB binary on every bundle would be a measurable cost in a test suite that
/// builds hundreds of them.
fn agent_build_hash() -> Option<String> {
    use sha2::{Digest, Sha256};
    static HASH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HASH.get_or_init(|| {
        // On Linux follow the kernel's reference to the executing inode.
        // Reading the link as text and reopening that name can hash an
        // unrelated file after an atomic upgrade, including a literal file
        // whose name happens to end in " (deleted)".
        #[cfg(target_os = "linux")]
        let path = "/proc/self/exe";
        #[cfg(not(target_os = "linux"))]
        let path = std::env::current_exe().ok()?;
        let mut file = std::fs::File::open(path).ok()?;
        let mut hasher = Sha256::new();
        // Streamed rather than read whole: this runs on the machine under test,
        // and a benchmark has no business allocating its own binary's size in
        // one buffer to compute a digest it could stream.
        std::io::copy(&mut file, &mut hasher).ok()?;
        Some(format!("sha256:{}", hex::encode(hasher.finalize())))
    })
    .clone()
}

impl BundleMeta {
    /// Accept only the canonical digest spelling emitted by the agent.
    /// Displaying this claim does not authenticate a release or its signer.
    pub fn reported_executable_hash(&self) -> Option<&str> {
        self.agent_build_hash.as_deref().filter(|hash| {
            hash.strip_prefix("sha256:").is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
        })
    }

    pub fn new(agent_version: &str) -> Self {
        Self {
            schema: BUNDLE_SCHEMA_VERSION.to_string(),
            protocol: PROTOCOL_VERSION.to_string(),
            agent_version: agent_version.to_string(),
            build_target: env!("DARCBENCH_TARGET").to_string(),
            build_profile: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
            .to_string(),
            generated_at: darcbench_protocol::Timestamp::now(),
            agent_build_hash: agent_build_hash(),
        }
    }
}

/// The [`RunRecord::stopped_because`] of an endurance run that spent the
/// logical writes its preflight announced. Verifiers compare the exact text.
pub const WRITE_ALLOWANCE_SPENT: &str = "Endurance stopped before the next storage cycle to keep \
                                         logical writes within the preflight budget.";

/// The run's own facts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: RunId,
    pub profile: Profile,
    /// Repetition policy selected by the operator. An explicit subset or a
    /// duration override still has a Custom publication profile. Older bundles
    /// did not record this distinction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_profile: Option<Profile>,
    /// Requested duration for cycling workloads, including the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_target_minutes: Option<u32>,
    pub state: RunState,
    pub started_at: darcbench_protocol::Timestamp,
    pub finished_at: darcbench_protocol::Timestamp,
    pub duration_ms: u64,
    pub modules: Vec<ModuleRef>,
    /// Digest of the environment snapshot at run start.
    pub environment_digest: String,
    /// SHA-256 over the first event_count canonical envelopes, each followed
    /// by LF. The last signed event is score.final. The following report and
    /// terminal notifications are outside this digest.
    pub events_digest: String,
    pub event_count: u64,
    /// Why the agent stopped the run early, if it did.
    ///
    /// A run that ends short is `Cancelled` and `Interrupted` either way, and
    /// without this a watchdog abort would be indistinguishable from an
    /// operator pressing stop. The two mean entirely different things to
    /// whoever reads the result. The one reason a `Completed` run can carry
    /// is [`WRITE_ALLOWANCE_SPENT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_because: Option<String>,
    /// Safety guards that could not be enforced on this host, named.
    ///
    /// A guard that is armed and never fires and a guard that was never armed
    /// produce identical bundles otherwise, and they are not the same claim.
    /// The runtime load ceiling is the first entry: inside a container without
    /// a namespaced `/proc`, `/proc/stat` describes the host, so enforcing it
    /// would abort a correctly-behaving run for other tenants' work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards_not_enforced: Vec<String>,
    /// Comparability facts a module declared and this bundle does not carry.
    ///
    /// Each entry is `module_id/key`. Empty is the healthy state and the
    /// common one.
    ///
    /// # Why this is recorded rather than assumed
    ///
    /// Every module's manifest carries a `comparability` list: the facts that
    /// must match for two of its results to mean the same thing - a PHP
    /// version, a scale factor, a storage driver. The list is how a reader, or
    /// a comparison, knows when a difference is the machine and when it is the
    /// measurement.
    ///
    /// It was documentation that nothing checked. An audit of a live bundle
    /// found that most declared keys resolved to nothing at all:
    /// `cpu.mixed` declared `params.threads` and recorded `threads`;
    /// `database.oltp` declared `postgres_image` and recorded the version but
    /// never the image; `deployment.container` declared `storage_driver`,
    /// which is the single fact that decides whether two of its numbers may be
    /// compared, and recorded nothing of the kind.
    ///
    /// So the list is now resolved against the bundle when the bundle is
    /// written, and whatever does not resolve is named here. The same choice
    /// `ScoreCard::unreferenced_metrics` makes about a metric with no anchor:
    /// surfaced rather than dropped, because a promise that quietly does not
    /// hold is worse than one that was never made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comparability_not_recorded: Vec<String>,
}

pub const COMPARABILITY_CONTEXT_KEY: &str = "darcbench.comparability";
pub const COMPARABILITY_SCHEMA: &str = "darcbench.comparability/1";

/// Canonical comparability evidence embedded in a module's open context map.
///
/// Keeping this inside `ModuleResult.context` is intentional: readers of
/// `darcbench.bundle/1` already preserve unknown context entries, whereas a
/// new structural field would be discarded by an older reader and invalidate
/// a newer bundle's signature when it was reconstructed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComparabilityRecord {
    pub schema: String,
    pub module_major: u64,
    pub facts: BTreeMap<String, serde_json::Value>,
    pub fingerprint: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ComparabilityRecordError {
    #[error("module version is not semantic: {0}")]
    InvalidModuleVersion(String),
    #[error("comparability fact is missing: {0}")]
    MissingFact(String),
    #[error("comparability context record is malformed")]
    Malformed,
    #[error("comparability schema is unsupported: {0}")]
    UnsupportedSchema(String),
    #[error("comparability fingerprint does not match its facts")]
    FingerprintMismatch,
    #[error("comparability record could not be canonicalised: {0}")]
    Canonical(#[from] crate::canonical::CanonicalError),
}

fn module_major(version: &str) -> Result<u64, ComparabilityRecordError> {
    let mut parts = version.split('.');
    let major = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ComparabilityRecordError::InvalidModuleVersion(version.to_string()))?;
    let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
    let patch = parts.next().and_then(|part| part.parse::<u64>().ok());
    if minor.is_none() || patch.is_none() || parts.next().is_some() {
        return Err(ComparabilityRecordError::InvalidModuleVersion(
            version.to_string(),
        ));
    }
    Ok(major)
}

fn comparability_payload(
    module: &darcbench_protocol::ModuleResult,
    module_major: u64,
    facts: &BTreeMap<String, serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "schema": COMPARABILITY_SCHEMA,
        "module_id": module.module.id.as_str(),
        "module_major": module_major,
        "facts": facts,
    })
}

/// Resolves one declared fact to the exact JSON value the module used.
pub fn comparability_value(
    key: &str,
    module: &darcbench_protocol::ModuleResult,
    meta: &BundleMeta,
    environment: &serde_json::Value,
) -> Option<serde_json::Value> {
    recorded_value(key, module, meta, environment)
        .filter(|value| observed_fact(module.module.id.as_str(), key, value))
}

/// Two probes failing in the same way cannot establish equal settings.
/// Preserve empty Valkey save schedules, which explicitly turn snapshots off.
fn observed_fact(id: &str, key: &str, value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::String(text) => match text.trim() {
            "" => id == "database.cache" && key == "save" && text.is_empty(),
            "unknown" | "no output" => false,
            "opcache.enable=unknown for the web SAPI"
            | "opcache.enable=no output for the web SAPI"
                if id == "wordpress.site" && key == "opcache" =>
            {
                false
            }
            "mixed" | "unobserved" if key == "startup_wait_method" => false,
            _ => true,
        },
        _ => true,
    }
}

/// In these contexts the producer and measurement verifier use nested
/// objects. A literal dotted key would give a second source for one fact.
fn nested_fact(key: &str) -> Option<(&str, &str)> {
    let (parent, field) = key.split_once('.')?;
    matches!(parent, "plan" | "capacity" | "php" | "node").then_some((parent, field))
}

fn recorded_value(
    key: &str,
    module: &darcbench_protocol::ModuleResult,
    meta: &BundleMeta,
    environment: &serde_json::Value,
) -> Option<serde_json::Value> {
    if let Some(rest) = key.strip_prefix("module.") {
        return match rest {
            "version" => module_major(&module.module.version)
                .ok()
                .map(serde_json::Value::from),
            "id" => Some(serde_json::Value::String(module.module.id.to_string())),
            _ => None,
        };
    }
    if let Some(rest) = key.strip_prefix("agent.") {
        return match rest {
            "build_target" if !meta.build_target.is_empty() => {
                Some(serde_json::Value::String(meta.build_target.clone()))
            }
            "build_profile" if !meta.build_profile.is_empty() => {
                Some(serde_json::Value::String(meta.build_profile.clone()))
            }
            "version" if !meta.agent_version.is_empty() => {
                Some(serde_json::Value::String(meta.agent_version.clone()))
            }
            _ => None,
        };
    }
    // Only the inventory can supply a platform fact. In particular, a module
    // must not override the architecture by adding a dotted context key.
    if key.starts_with("platform.") {
        return walk(environment, key).cloned();
    }
    if let Some((parent, field)) = nested_fact(key) {
        return module.context.get(parent)?.get(field).cloned();
    }
    if crate::evidence::comparability_keys(module.module.id.as_str(), &module.module.version)
        .is_some_and(|required| required.contains(&key))
    {
        return module.context.get(key).cloned();
    }
    module
        .context
        .get(key)
        .or_else(|| {
            let (head, rest) = key.split_once('.')?;
            walk(module.context.get(head)?, rest)
        })
        .or_else(|| walk(environment, key))
        .cloned()
}

pub fn build_comparability_record(
    module: &darcbench_protocol::ModuleResult,
    meta: &BundleMeta,
    environment: &serde_json::Value,
    declared: &[String],
) -> Result<ComparabilityRecord, ComparabilityRecordError> {
    let module_major = module_major(&module.module.version)?;
    let mut keys = declared.to_vec();
    keys.push("module.version".to_string());
    keys.sort();
    keys.dedup();

    let mut facts = BTreeMap::new();
    for key in keys {
        let value = comparability_value(&key, module, meta, environment)
            .ok_or_else(|| ComparabilityRecordError::MissingFact(key.clone()))?;
        facts.insert(key, value);
    }
    let fingerprint =
        crate::canonical::canonical_digest(&comparability_payload(module, module_major, &facts))?;
    Ok(ComparabilityRecord {
        schema: COMPARABILITY_SCHEMA.to_string(),
        module_major,
        facts,
        fingerprint,
    })
}

/// Attaches complete records and returns every fact that could not be recorded.
pub fn attach_comparability_records(
    modules: &mut [darcbench_protocol::ModuleResult],
    meta: &BundleMeta,
    environment: &serde_json::Value,
    declared: &dyn Fn(&darcbench_protocol::ModuleId) -> Vec<String>,
) -> Vec<String> {
    let mut missing = Vec::new();
    for index in 0..modules.len() {
        let (earlier, rest) = modules.split_at_mut(index);
        let module = &mut rest[0];
        if module.metrics.is_empty() {
            continue;
        }
        if module.context.contains_key(COMPARABILITY_CONTEXT_KEY) {
            missing.push(format!("{}/reserved_context_collision", module.module.id));
            continue;
        }
        let declared = declared(&module.module.id);
        let mut required = declared.clone();
        required.push("module.version".to_string());
        required.sort();
        required.dedup();
        let unresolved = required
            .into_iter()
            .filter(|key| comparability_value(key, module, meta, environment).is_none())
            .collect::<Vec<_>>();
        if !unresolved.is_empty() {
            missing.extend(
                unresolved
                    .into_iter()
                    .map(|key| format!("{}/{key}", module.module.id)),
            );
            continue;
        }
        match build_comparability_record(module, meta, environment, &declared) {
            Ok(record) => match serde_json::to_value(record) {
                Ok(value) => {
                    module
                        .context
                        .insert(COMPARABILITY_CONTEXT_KEY.to_string(), value);
                    // Compute each record independently before reusing any
                    // equal settings from the previous cycle.
                    module.share_repeated_context(earlier);
                }
                Err(_) => missing.push(format!("{}/fingerprint", module.module.id)),
            },
            Err(ComparabilityRecordError::MissingFact(key)) => {
                missing.push(format!("{}/{key}", module.module.id));
            }
            Err(_) => missing.push(format!("{}/fingerprint", module.module.id)),
        }
    }
    missing.sort();
    missing.dedup();
    missing
}

/// Check a record's own digest. This alone says nothing about whether the
/// facts match the bundle. Use [bound_comparability_record] for comparisons.
pub fn verified_comparability_record(
    module: &darcbench_protocol::ModuleResult,
) -> Result<Option<ComparabilityRecord>, ComparabilityRecordError> {
    let Some(value) = module.context.get(COMPARABILITY_CONTEXT_KEY) else {
        return Ok(None);
    };
    let record: ComparabilityRecord =
        serde_json::from_value(value.clone()).map_err(|_| ComparabilityRecordError::Malformed)?;
    if record.schema != COMPARABILITY_SCHEMA {
        return Err(ComparabilityRecordError::UnsupportedSchema(record.schema));
    }
    if module_major(&module.module.version)? != record.module_major {
        return Err(ComparabilityRecordError::FingerprintMismatch);
    }
    let expected = crate::canonical::canonical_digest(&comparability_payload(
        module,
        record.module_major,
        &record.facts,
    ))?;
    if expected != record.fingerprint {
        return Err(ComparabilityRecordError::FingerprintMismatch);
    }
    Ok(Some(record))
}

/// Verify the facts against the source fields covered by the signature.
/// Missing data gives no comparison. A conflicting assertion is an error.
/// Historical facts can still be inspected, but the reader must establish
/// coverage of the versioned contract before claiming comparability.
pub fn bound_comparability_record(
    module: &darcbench_protocol::ModuleResult,
    meta: &BundleMeta,
    environment: &serde_json::Value,
) -> Result<Option<ComparabilityRecord>, ComparabilityRecordError> {
    let contract =
        crate::evidence::comparability_keys(module.module.id.as_str(), &module.module.version);
    if contract.is_some_and(|required| {
        required
            .iter()
            .any(|key| nested_fact(key).is_some() && module.context.contains_key(key))
    }) {
        return Err(ComparabilityRecordError::Malformed);
    }
    let Some(record) = verified_comparability_record(module)? else {
        return Ok(None);
    };
    if let Some(required) = contract {
        let expected = required.len() + usize::from(!required.contains(&"module.version"));
        if record.facts.len() != expected
            || required.iter().any(|key| !record.facts.contains_key(*key))
        {
            return Ok(None);
        }
    }
    if !record.facts.contains_key("module.version") {
        return Ok(None);
    }
    let mut observed = true;
    for (key, value) in &record.facts {
        if key.starts_with("darcbench.")
            || recorded_value(key, module, meta, environment).as_ref() != Some(value)
        {
            return Err(ComparabilityRecordError::FingerprintMismatch);
        }
        // Finish checking every binding even if an older record contains a
        // placeholder. An unresolved fact cannot conceal a different mismatch.
        observed &= observed_fact(module.module.id.as_str(), key, value);
    }
    Ok(observed.then_some(record))
}

/// Whether a declared comparability key resolves to a fact this bundle carries.
///
/// The module reference, agent metadata and inventory supply `module.*`,
/// `agent.*` and `platform.*` respectively. The module supplies `plan.*`,
/// `capacity.*`, `php.*` and `node.*` as objects, and other facts as literal keys.
/// Unversioned lookups also search dotted paths and the inventory.
pub fn comparability_key_resolves(
    key: &str,
    module: &darcbench_protocol::ModuleResult,
    meta: &BundleMeta,
    environment: &serde_json::Value,
) -> bool {
    comparability_value(key, module, meta, environment).is_some()
}

/// Follows a dotted path into a JSON value.
///
/// Tries the whole remaining key at each level before descending, so a literal
/// key containing a dot - and several modules have one - is found rather than
/// mistaken for a path.
fn walk<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    if let Some(found) = value.get(key) {
        return Some(found);
    }
    let (head, rest) = key.split_once('.')?;
    walk(value.get(head)?, rest)
}

/// Every declared comparability fact this bundle does not carry, as
/// `module_id/key`.
///
/// `declared` is the manifest list for each module id, which the caller has
/// because it has the registry and this crate deliberately does not.
pub fn comparability_not_recorded(
    modules: &[darcbench_protocol::ModuleResult],
    meta: &BundleMeta,
    environment: &serde_json::Value,
    declared: &dyn Fn(&darcbench_protocol::ModuleId) -> Vec<String>,
) -> Vec<String> {
    let mut missing = Vec::new();
    for module in modules {
        // A module that failed recorded no context, and reporting every one of
        // its declared keys as missing would bury the real cases in noise from
        // a module that never ran.
        if module.metrics.is_empty() {
            continue;
        }
        for key in declared(&module.module.id) {
            if !comparability_key_resolves(&key, module, meta, environment) {
                missing.push(format!("{}/{key}", module.module.id));
            }
        }
    }
    missing.sort();
    missing.dedup();
    missing
}

/// Zero-based indices into the ordered module telemetry events in a run.
/// The half-open interval covers ticks recorded during this cycle, including
/// an interrupted attempt. Its first delta can cross the start boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleWindow {
    pub cycle: u32,
    pub start: usize,
    pub end: usize,
}

/// Aggregated telemetry over the measured window.
///
/// Summarised rather than shipped raw: a 60-minute endurance run at 1 Hz is
/// 3600 samples per field, which does not belong in a shareable bundle. The
/// full series stays in the run directory.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySummary {
    pub samples: usize,
    /// Absent from single-pass and historical runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycle_windows: Vec<CycleWindow>,
    /// Coverage counters distinguish historical unknowns from measured zeroes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_samples: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_external_samples: Option<usize>,
    /// Independent tick counts for load, visible memory and swap. Historical
    /// summaries without this object cannot establish field coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procfs_samples: Option<ProcfsSamples>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_cpu: Option<CgroupCpuSummary>,
    pub cpu_busy_pct_mean: f64,
    /// Peak CPU use by work that was not this benchmark, as a percentage of the
    /// machine.
    ///
    /// The evidence behind `WarningCode::ExternalLoad` and behind the run being
    /// stopped by the load ceiling, so it belongs in the shareable bundle: a
    /// reader deciding whether to trust a degraded result needs to see how much
    /// competition there was, not only that there was some.
    #[serde(default)]
    pub cpu_external_busy_pct_max: f64,
    pub cpu_steal_pct_max: f64,
    pub cpu_steal_pct_mean: f64,
    pub cpu_iowait_pct_mean: f64,
    pub load1_max: f64,
    /// Reporting only. Independent of the host and cgroup memory budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_rss: Option<AgentRss>,
    pub mem_used_bytes_max: u64,
    pub swap_used_bytes_max: u64,
    pub cpu_freq_mhz_first: Option<f64>,
    pub cpu_freq_mhz_last: Option<f64>,
    pub cpu_temp_c_max: Option<f64>,
    /// Lowest observed distance to a critical threshold on the same sensor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_critical_margin_c_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_critical_margin_samples: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cpu_critical_margin_partial: bool,
    /// Frozen core count and any alarm or cooling maximum seen in this series.
    /// Omitted for legacy, package, die and thermal-zone observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_core_coverage: Option<darcbench_protocol::events::CoreCoverage>,
    pub psi_cpu_some_avg10_max: Option<f64>,
}

/// Process RSS at telemetry ticks. Endpoints correspond to the scheduled
/// ticks even when the first or last reading is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRss {
    pub samples: usize,
    pub min_bytes: u64,
    pub max_bytes: u64,
    pub first_bytes: Option<u64>,
    pub last_bytes: Option<u64>,
}

impl AgentRss {
    fn fits(self, ticks: usize) -> bool {
        if ticks == 0
            || self.samples == 0
            || self.samples > ticks
            || self.min_bytes == 0
            || self.min_bytes > self.max_bytes
            || !self.min_bytes.is_multiple_of(1024)
            || !self.max_bytes.is_multiple_of(1024)
            || (ticks == 1 && self.first_bytes != self.last_bytes)
        {
            return false;
        }
        let ends = [self.first_bytes, self.last_bytes];
        let values = ends.into_iter().take(ticks.min(2)).flatten();
        if !values
            .clone()
            .all(|n| (self.min_bytes..=self.max_bytes).contains(&n) && n.is_multiple_of(1024))
        {
            return false;
        }
        // Reserve a distinct interior observation for each extremum that
        // is absent from the endpoint ticks. Missing endpoints stay missing.
        let endpoints = values.count();
        let needed = usize::from(!ends.contains(&Some(self.min_bytes)))
            + usize::from(
                self.min_bytes != self.max_bytes && !ends.contains(&Some(self.max_bytes)),
            );
        (endpoints + needed..=endpoints + ticks.saturating_sub(2)).contains(&self.samples)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcfsSamples {
    pub load1: usize,
    pub memory: usize,
    pub swap: usize,
}

/// Observed cgroup v2 subtree deltas. An unreadable optional counter in any
/// included interval leaves its aggregate absent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CgroupCpuSummary {
    pub intervals: usize,
    pub elapsed_usec: u64,
    pub usage_usec: u64,
    pub periods: Option<u64>,
    pub throttled_periods: Option<u64>,
    pub throttled_usec: Option<u64>,
}

impl CgroupCpuSummary {
    /// Wall intervals cover disjoint parts of the run. Each reported
    /// interval has at least one microsecond. CPU usage and throttling
    /// are cumulative across CPUs and can exceed elapsed wall time.
    fn fits(&self, samples: usize, duration_ms: u64) -> bool {
        self.intervals != 0
            && self.intervals <= samples
            && self.elapsed_usec >= self.intervals as u64
            && self.elapsed_usec / 1000 <= duration_ms
    }
}

impl TelemetrySummary {
    fn plausible_procfs(&self) -> bool {
        let Some(counts) = self.procfs_samples else {
            return true;
        };
        self.samples > 0
            && counts.load1.max(counts.memory).max(counts.swap) <= self.samples
            && self.load1_max.is_finite()
            && self.load1_max >= 0.0
            && (counts.load1 > 0 || self.load1_max == 0.0)
            && (counts.memory > 0 || self.mem_used_bytes_max == 0)
            && (counts.swap > 0 || self.swap_used_bytes_max == 0)
    }

    /// Busy, steal and I/O wait are disjoint shares over the same CPU
    /// intervals. Residual load uses a subset of those intervals and only
    /// has a maximum. It may exceed the mean busy share.
    fn plausible_cpu(&self) -> bool {
        let busy = self.cpu_busy_pct_mean;
        let steal = self.cpu_steal_pct_mean;
        let wait = self.cpu_iowait_pct_mean;
        let peak = self.cpu_steal_pct_max;
        let residual = self.cpu_external_busy_pct_max;
        let rates = [busy, steal, wait, peak, residual];
        let count = self.cpu_samples.unwrap_or(self.samples);
        if count == 0 {
            return rates.into_iter().all(|v| v == 0.0);
        }
        // Allow rounding in the counter ratios, summation and division.
        // Cap the allowance even for untrusted counts far beyond the
        // agent's maximum runtime at one observation per second.
        let n = count as f64;
        let slack = 1.0 + ((n + 8.0) * f64::EPSILON).min(1e-8);
        rates.into_iter().all(|v| (0.0..=100.0).contains(&v))
            && busy + steal + wait <= 100.0 * slack
            && steal <= peak * slack
            && peak <= steal * n * slack
            && residual <= busy * n * slack
            && (self.cpu_external_samples != Some(0) || residual == 0.0)
    }

    /// Builds a summary from a telemetry series.
    pub fn from_samples(samples: &[darcbench_inventory::TelemetrySnapshot]) -> Self {
        let mut summary = totals::Totals::default();
        for tick in samples {
            summary.observe(tick);
        }
        summary.finish()
    }

    /// Fractional clock drop between the first and last observation.
    ///
    /// This describes two readings. Frequency alone cannot identify a power
    /// limit, throttling, a change in the mix of work or the use of credits.
    pub fn frequency_drop(&self) -> Option<f64> {
        match (self.cpu_freq_mhz_first, self.cpu_freq_mhz_last) {
            (Some(first), Some(last)) if first > 0.0 => Some(1.0 - (last / first)),
            _ => None,
        }
    }
}

/// A complete, self-contained result.
///
/// Field order in the struct is irrelevant: canonicalisation sorts keys, which
/// is what the signature covers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bundle {
    pub meta: BundleMeta,
    pub run: RunRecord,
    /// Environment snapshot. Serialised under the ambient redaction policy, so
    /// a bundle written for sharing has identifying fields already removed.
    pub environment: Inventory,
    /// Raw, immutable evidence.
    #[serde(deserialize_with = "crate::input::read_modules")]
    pub modules: Vec<darcbench_protocol::ModuleResult>,
    /// Derived. Always recomputable from `modules` + the named scoring model.
    pub scores: ScoreCard,
    pub verdict: Verdict,
    pub telemetry: TelemetrySummary,
    /// Observations that accompanied the retention comparison.
    ///
    /// Derived from `scores.sustained` and the telemetry series together, and
    /// recorded rather than recomputed on read because the full series does not
    /// travel with the bundle - `TelemetrySummary` exists precisely so an hour
    /// of 1 Hz samples does not. Absent for every profile that does not cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sustained_diagnosis: Option<crate::diagnosis::SustainedDiagnosis>,
    /// Present once the bundle has been signed. Excluded from the signed bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<Signature>,
}

#[derive(Clone, Copy)]
enum Document {
    SigningPayload,
    FullBundle,
}

/// Canonicalize one module at a time. In an Endurance run the same workload
/// can contribute thousands of independent sets of samples.
struct CanonicalModules<'a>(&'a [darcbench_protocol::ModuleResult]);

impl Serialize for CanonicalModules<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for result in self.0 {
            let value =
                crate::canonical::canonical_value(result).map_err(serde::ser::Error::custom)?;
            seq.serialize_element(&value)?;
        }
        seq.end()
    }
}

/// Older producers copied service logs or CLI output into these messages.
/// Match the source of the text, including errors wrapped by cleanup. A
/// signature authenticates the original string but cannot make it public.
/// This recognises specific historical templates, not arbitrary secrets.
pub fn legacy_container_diagnostic(id: &str, message: &str) -> bool {
    if !matches!(
        id,
        "database.cache" | "database.oltp" | "deployment.container" | "wordpress.site"
    ) {
        return false;
    }
    if message.contains("nothing was measured. It said: ")
        || message.contains("is installed but its daemon did not answer: ")
        || message.contains(
            "the fixture was not imported, so the site is not the one this module measures: ",
        )
        || message.contains("or reported checksum ")
    {
        return true;
    }
    // The old Start variant also carried the static missing-image hint.
    // It contains a pinned catalogue reference, with no child output.
    let Some((_, detail)) = message.split_once(" failed to start the container: ") else {
        return false;
    };
    let pinned = detail
        .strip_prefix("preload ")
        .and_then(|s| s.strip_suffix(" on the local runtime before running this module. Automatic downloads are disabled"))
        .and_then(|s| s.split_once("@sha256:"));
    !pinned.is_some_and(|(name, digest)| {
        matches!(
            name,
            "postgres" | "valkey/valkey" | "busybox" | "mariadb" | "wordpress"
        ) && digest.len() == 64
            && digest.bytes().all(|c| c.is_ascii_hexdigit())
    })
}

impl Bundle {
    /// Measure the exact formatted JSON without allocating a second bundle.
    pub fn pretty_json_len(&self) -> std::io::Result<u64> {
        struct Counter(u64);
        impl std::io::Write for Counter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self
                    .0
                    .checked_add(bytes.len() as u64)
                    .ok_or_else(|| std::io::Error::other("JSON byte count overflow"))?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut counter = Counter(0);
        serde_json::to_writer_pretty(&mut counter, self).map_err(std::io::Error::other)?;
        Ok(counter.0)
    }

    /// Resolve comparison facts with the same redaction used when signing.
    pub fn comparison_environment(&self) -> serde_json::Value {
        use darcbench_inventory::redact::{with_policy, RedactionPolicy};
        with_policy(RedactionPolicy::Redact, || {
            serde_json::to_value(&self.environment).unwrap_or(serde_json::Value::Null)
        })
    }

    /// Structural checks that do not require access to the local event log.
    /// Older runs have no per-cycle coordinates or CPU coverage counters.
    pub fn telemetry_consistent(&self) -> bool {
        let t = &self.telemetry;
        let current = self.run.workload_profile.is_some();
        if let Some(coverage) = t.cpu_core_coverage {
            if !current
                || t.samples == 0
                || coverage.channels == 0
                || Some(coverage.channels) != self.environment.cpu.physical_cores
                || (self.run.state == RunState::Completed
                    && (t.cpu_critical_margin_samples != Some(t.samples)
                        || coverage.must_stop(
                            t.cpu_temp_c_max,
                            t.cpu_critical_margin_c_min,
                            t.cpu_critical_margin_partial,
                            false,
                        )))
            {
                return false;
            }
        }
        if t.agent_rss
            .is_some_and(|rss| !current || !rss.fits(t.samples))
            || !t.plausible_procfs()
            || (current && !t.plausible_cpu())
            || (current
                && self.run.state == RunState::Completed
                && t.cpu_critical_margin_c_min
                    .is_some_and(|margin| margin <= 0.0))
            || t.cpu_samples.is_some_and(|n| n > t.samples)
            || t.cpu_external_samples
                .is_some_and(|n| n > t.cpu_samples.unwrap_or(t.samples))
            || t.cpu_critical_margin_samples
                .is_some_and(|n| n > t.samples || (n > 0) != t.cpu_critical_margin_c_min.is_some())
            || t.cgroup_cpu
                .as_ref()
                .is_some_and(|c| !c.fits(t.samples, self.run.duration_ms))
            || self
                .sustained_diagnosis
                .as_ref()
                .is_some_and(|d| d.evidence.samples != t.samples)
        {
            return false;
        }
        if t.cycle_windows.is_empty() {
            return self.run.cycle_target_minutes.is_none() || self.modules.is_empty();
        }
        self.run.cycle_target_minutes.is_some()
            && t.cycle_windows.iter().enumerate().all(|(index, w)| {
                w.cycle as usize == index && w.start <= w.end && w.end <= t.samples
            })
            && t.cycle_windows
                .windows(2)
                .all(|pair| pair[0].end <= pair[1].start)
            && self
                .modules
                .iter()
                .all(|m| (m.cycle as usize) < t.cycle_windows.len())
    }

    /// Emit the outer object in DCJ/1 key order. Destructure every field so
    /// adding a member to the schema requires an explicit encoding decision.
    /// The signed payload always includes a diagnosis (possibly null). The
    /// stored document omits both absent optional fields.
    fn write_canonical_document(
        &self,
        document: Document,
        writer: impl std::io::Write,
    ) -> Result<(), crate::canonical::CanonicalError> {
        use crate::canonical::canonical_value;
        use serde::ser::{SerializeMap, Serializer};
        let Self {
            environment,
            meta,
            modules,
            run,
            scores,
            signature,
            sustained_diagnosis,
            telemetry,
            verdict,
        } = self;
        let mut serializer = serde_json::Serializer::new(writer);
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("environment", &canonical_value(environment)?)?;
        map.serialize_entry("meta", &canonical_value(meta)?)?;
        map.serialize_entry("modules", &CanonicalModules(modules))?;
        map.serialize_entry("run", &canonical_value(run)?)?;
        map.serialize_entry("scores", &canonical_value(scores)?)?;
        if let (Document::FullBundle, Some(sig)) = (document, signature) {
            map.serialize_entry("signature", &canonical_value(sig)?)?;
        }
        if matches!(document, Document::SigningPayload) || sustained_diagnosis.is_some() {
            map.serialize_entry(
                "sustained_diagnosis",
                &canonical_value(sustained_diagnosis)?,
            )?;
        }
        map.serialize_entry("telemetry", &canonical_value(telemetry)?)?;
        map.serialize_entry("verdict", &canonical_value(verdict)?)?;
        map.end()?;
        Ok(())
    }

    /// Ed25519 signing and verification need a contiguous message.
    fn canonical_document(
        &self,
        document: Document,
    ) -> Result<Vec<u8>, crate::canonical::CanonicalError> {
        let mut bytes = Vec::new();
        self.write_canonical_document(document, &mut bytes)?;
        Ok(bytes)
    }

    /// Keep recognised historical service diagnostics local. Module failures
    /// are repeated in the signed prefix of the corresponding event log.
    pub fn has_private_diagnostic(&self) -> bool {
        self.modules.iter().any(|m| {
            m.error
                .as_deref()
                .is_some_and(|message| legacy_container_diagnostic(m.module.id.as_str(), message))
        })
    }

    /// Encode a complete local API response in DCJ/1 order, one module at
    /// a time. A bundle requiring redaction cannot be served under its
    /// original signature. This encoding does not verify that signature
    /// or grant permission to publish a result.
    pub fn redacted_json(&self) -> Result<Option<Vec<u8>>, crate::canonical::CanonicalError> {
        if self.environment.has_private_mount_data() || self.has_private_diagnostic() {
            return Ok(None);
        }
        darcbench_inventory::redact::with_policy(
            darcbench_inventory::RedactionPolicy::Redact,
            || self.canonical_document(Document::FullBundle).map(Some),
        )
    }

    /// Signs the bundle in place.
    pub fn sign(&mut self, key: &AgentKey) -> Result<(), SigningError> {
        // New signatures must survive ordinary serialization even when the
        // caller explicitly re-signs a historical inventory. Remove private
        // mount details from the object itself before constructing the payload.
        self.environment.redact_for_signing();
        // The ambient thread policy must never affect the signed bytes.
        let bytes = darcbench_inventory::redact::with_policy(
            darcbench_inventory::redact::RedactionPolicy::Redact,
            || self.canonical_document(Document::SigningPayload),
        )?;
        self.signature = Some(key.sign_canonical(&bytes));
        Ok(())
    }

    /// Verify the typed bundle's signature. Use [`Bundle::from_json`] for
    /// external documents so no unsigned input is lost during parsing.
    pub fn verify_signature(&self) -> Result<(), SigningError> {
        let Some(signature) = &self.signature else {
            return Err(SigningError::BadSignature);
        };
        // Older agents signed raw mount fields. Verify exactly those fields,
        // including on new bundles, so inserting private data into a redacted
        // mount after signing cannot pass verification through normalization.
        darcbench_inventory::redact::with_legacy_mounts(|| {
            crate::signing::verify_canonical(signature, || {
                self.canonical_document(Document::SigningPayload)
            })
        })
    }

    /// SHA-256 over the canonical form of the *whole* bundle, signature
    /// included. This is the identifier used for deduplication and replay
    /// detection.
    pub fn digest(&self) -> Result<String, crate::canonical::CanonicalError> {
        use serde::ser::Error as _;
        // Batch small JSON writes without retaining the entire document.
        // Preserve the identity of historical evidence without exporting it.
        let mut writer = std::io::BufWriter::new(crate::canonical::StreamDigest::default());
        darcbench_inventory::redact::with_legacy_mounts(|| {
            self.write_canonical_document(Document::FullBundle, &mut writer)
        })?;
        let hasher = writer.into_inner().map_err(serde_json::Error::custom)?;
        Ok(format!("sha256:{}", hex::encode(hasher.finish())))
    }

    /// A recorded interruption or invalidation rules out displaying scores,
    /// even if their arithmetic is reproducible. Readers of saved files also
    /// need to check the signature, evidence, score card and local verdict.
    pub fn source_allows_scores(&self) -> bool {
        self.run.state == RunState::Completed && self.verdict.state != ResultState::Invalid
    }

    /// Result state a purely local bundle is entitled to claim.
    ///
    /// Never better than [`ResultState::SelfReported`], and only that once
    /// signed. Anything stronger requires a server that issued a nonce.
    pub fn local_result_state(&self) -> ResultState {
        if self.verdict.state == ResultState::Invalid {
            return ResultState::Invalid;
        }
        match self.signature {
            Some(_) => ResultState::SelfReported,
            None => ResultState::Local,
        }
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod comparability_tests {
    use super::*;
    use darcbench_protocol::{ModuleId, ModuleRef};

    fn module(context: serde_json::Value) -> darcbench_protocol::ModuleResult {
        let object = match context {
            serde_json::Value::Object(map) => map.into_iter().collect(),
            _ => Default::default(),
        };
        darcbench_protocol::ModuleResult {
            module: ModuleRef {
                id: ModuleId::new("cpu.mixed").unwrap(),
                version: "1.0.1".into(),
            },
            status: darcbench_protocol::metrics::ModuleStatus::Completed,
            cycle: 0,
            started_at: darcbench_protocol::Timestamp::now(),
            finished_at: darcbench_protocol::Timestamp::now(),
            duration_ms: 1.0,
            metrics: vec![],
            warnings: vec![],
            error: None,
            context: object,
        }
    }

    #[test]
    fn a_declared_key_resolves_only_if_the_bundle_carries_it() {
        let result = module(serde_json::json!({
            "threads": 8,
            "plan": { "single_bytes": 1024 },
            // A literal key containing a dot, which several modules have. It
            // must be found as itself rather than walked into as a path.
            "shape.single.threads": 1,
        }));
        let meta = BundleMeta::new("0.1.0");
        let environment = serde_json::json!({
            "platform": { "architecture": "x86_64" },
            "cpu": { "model": "example" },
        });
        let resolves = |key: &str| comparability_key_resolves(key, &result, &meta, &environment);

        // Module context, flat and by path.
        assert!(resolves("threads"));
        assert!(resolves("plan.single_bytes"));
        assert!(resolves("shape.single.threads"));
        // The environment, by path.
        assert!(resolves("platform.architecture"));
        // Bundle-level facts.
        assert!(resolves("module.version"));
        assert!(resolves("agent.build_target"));

        // And the four shapes of the defect this exists to catch: a key that
        // names the input rather than the recorded fact, one under the wrong
        // root, one that is simply absent, and one that names a namespace with
        // no leaf.
        assert!(!resolves("params.threads"));
        assert!(!resolves("cpu.architecture"));
        assert!(!resolves("storage_driver"));
        assert!(!resolves("agent.nonsense"));
    }

    #[test]
    fn a_module_that_produced_nothing_is_not_reported_as_missing_everything() {
        // A module that failed recorded no context. Listing every key it
        // declared would bury the real cases under noise from one that never
        // ran, and the reason it failed is already on the result.
        let mut failed = module(serde_json::json!({}));
        failed.status = darcbench_protocol::metrics::ModuleStatus::Failed;
        let meta = BundleMeta::new("0.1.0");
        let missing = comparability_not_recorded(
            std::slice::from_ref(&failed),
            &meta,
            &serde_json::json!({}),
            &|_| vec!["threads".to_string(), "plan.single_bytes".to_string()],
        );
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn what_is_missing_is_named_with_the_module_that_promised_it() {
        let mut ran = module(serde_json::json!({ "threads": 8 }));
        ran.metrics.push(darcbench_protocol::metrics::Metric {
            key: "x".into(),
            label: "x".into(),
            unit: "x".into(),
            value: 1.0,
            direction: darcbench_protocol::Direction::HigherIsBetter,
            summary: darcbench_protocol::stats::summarize(&[1.0]).unwrap(),
            samples: vec![],
            outliers: vec![],
            measures_dispersion: false,
            tail_quantile: false,
        });
        let meta = BundleMeta::new("0.1.0");
        let missing = comparability_not_recorded(
            std::slice::from_ref(&ran),
            &meta,
            &serde_json::json!({}),
            &|_| vec!["threads".to_string(), "params.threads".to_string()],
        );
        assert_eq!(missing, vec!["cpu.mixed/params.threads".to_string()]);
    }

    #[test]
    fn known_facts_have_one_source_even_without_a_fingerprint() {
        use serde_json::json;

        let meta = BundleMeta::new("0.3.0-rc.1");
        for (id, version, key) in [
            ("memory.bandwidth", "3.0.0", "plan.llc_bytes"),
            ("wordpress.site", "2.0.0", "capacity.workers"),
            ("php.runtime", "2.0.0", "php.version"),
            ("node.runtime", "3.0.0", "node.version"),
        ] {
            let (parent, field) = key.split_once('.').unwrap();
            let environment = json!({ (parent): { (field): 16 } });
            let mut m = module(json!({ (key): 8 }));
            m.module.id = ModuleId::new(id).unwrap();
            m.module.version = version.into();
            assert_eq!(comparability_value(key, &m, &meta, &environment), None);
            m.context.insert(parent.into(), json!({(field): 4}));
            assert_eq!(
                comparability_value(key, &m, &meta, &environment),
                Some(json!(4))
            );
            assert!(bound_comparability_record(&m, &meta, &environment).is_err());
            m.context.remove(key);
            assert!(bound_comparability_record(&m, &meta, &environment)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn runtime_fingerprints_bind_to_the_interpreter_objects() {
        use serde_json::json;
        let meta = BundleMeta::new("0.3.0-rc.1");
        for (id, version, runtime) in [
            (
                "php.runtime",
                "2.0.0",
                json!({
                    "php": {"version": "8.3.1", "sapi": "cli", "opcache_enabled": false, "zts": false}
                }),
            ),
            (
                "node.runtime",
                "3.0.0",
                json!({
                    "node": {"version": "v24.0.1", "v8": "13.6", "jitless": false}
                }),
            ),
        ] {
            let mut m = measured_module(runtime, version);
            m.module.id = ModuleId::new(id).unwrap();
            m.context
                .insert("startup_wait_method".into(), json!("pidfd_poll"));
            let keys = crate::evidence::comparability_keys(id, version).unwrap();
            let missing = attach_comparability_records(
                std::slice::from_mut(&mut m),
                &meta,
                &json!({}),
                &|_| keys.iter().map(|k| k.to_string()).collect(),
            );
            assert!(missing.is_empty(), "{missing:?}");
            assert!(bound_comparability_record(&m, &meta, &json!({}))
                .unwrap()
                .is_some());
            let parent = id.split_once('.').unwrap().0;
            m.context[parent]["version"] = json!("different");
            assert!(bound_comparability_record(&m, &meta, &json!({})).is_err());
        }
    }

    fn measured_module(
        context: serde_json::Value,
        version: &str,
    ) -> darcbench_protocol::ModuleResult {
        let mut result = module(context);
        result.module.version = version.to_string();
        result.metrics.push(darcbench_protocol::metrics::Metric {
            key: "x".into(),
            label: "x".into(),
            unit: "x".into(),
            value: 1.0,
            direction: darcbench_protocol::Direction::HigherIsBetter,
            summary: darcbench_protocol::stats::summarize(&[1.0]).unwrap(),
            samples: vec![],
            outliers: vec![],
            measures_dispersion: false,
            tail_quantile: false,
        });
        result
    }

    #[test]
    fn failed_probes_do_not_establish_equal_settings() {
        use serde_json::json;
        for (id, key, value) in [
            ("database.cache", "save", json!("unknown")),
            ("deployment.container", "storage_driver", json!("no output")),
            (
                "wordpress.site",
                "opcache",
                json!("opcache.enable=unknown for the web SAPI"),
            ),
            ("php.runtime", "startup_wait_method", json!("mixed")),
            ("node.runtime", "startup_wait_method", json!("unobserved")),
            ("storage.mixed", "filesystem", json!("  ")),
            ("database.oltp", "postgres_version", json!(null)),
        ] {
            assert!(!observed_fact(id, key, &value));
        }
        assert!(observed_fact("database.cache", "save", &json!("")));
        assert!(observed_fact("web.static", "tls_resumption", &json!(false)));
        assert!(!observed_fact("database.cache", "save", &json!(" ")));
    }

    #[test]
    fn legacy_placeholder_records_still_check_all_other_bindings() {
        use serde_json::json;
        let mut m = measured_module(json!({"threads": 8}), "1.1.1");
        let meta = BundleMeta::new("0.1.0");
        let environment = json!({ "platform": { "architecture": "unknown" } });
        let keys = ["threads", "agent.build_target", "platform.architecture"].map(String::from);
        let missing = attach_comparability_records(
            std::slice::from_mut(&mut m),
            &meta,
            &environment,
            &|_| keys.to_vec(),
        );
        assert_eq!(missing, ["cpu.mixed/platform.architecture"]);
        assert!(!m.context.contains_key(COMPARABILITY_CONTEXT_KEY));

        let facts = BTreeMap::from([
            ("module.version".into(), json!(1)),
            ("platform.architecture".into(), json!("unknown")),
            ("threads".into(), json!(8)),
            ("agent.build_target".into(), json!(meta.build_target)),
        ]);
        let fingerprint =
            crate::canonical::canonical_digest(&comparability_payload(&m, 1, &facts)).unwrap();
        let record = ComparabilityRecord {
            schema: COMPARABILITY_SCHEMA.to_owned(),
            module_major: 1,
            facts,
            fingerprint,
        };
        m.context
            .insert(COMPARABILITY_CONTEXT_KEY.into(), json!(record));
        assert!(verified_comparability_record(&m).unwrap().is_some());
        assert!(bound_comparability_record(&m, &meta, &environment)
            .unwrap()
            .is_none());
        m.context.insert("threads".into(), json!(2));
        assert!(matches!(
            bound_comparability_record(&m, &meta, &environment),
            Err(ComparabilityRecordError::FingerprintMismatch)
        ));
    }

    #[test]
    fn fingerprints_are_order_independent_and_compare_module_majors() {
        let meta = BundleMeta::new("0.1.0");
        let environment = serde_json::json!({ "platform": { "architecture": "x86_64" } });
        let v1 = measured_module(serde_json::json!({ "threads": 8 }), "1.0.0");
        let v1_minor = measured_module(serde_json::json!({ "threads": 8 }), "1.9.7");
        let v2 = measured_module(serde_json::json!({ "threads": 8 }), "2.0.0");
        let a = build_comparability_record(
            &v1,
            &meta,
            &environment,
            &["threads".into(), "platform.architecture".into()],
        )
        .unwrap();
        let b = build_comparability_record(
            &v1_minor,
            &meta,
            &environment,
            &[
                "platform.architecture".into(),
                "threads".into(),
                "threads".into(),
            ],
        )
        .unwrap();
        let c = build_comparability_record(
            &v2,
            &meta,
            &environment,
            &["threads".into(), "platform.architecture".into()],
        )
        .unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_ne!(a.fingerprint, c.fingerprint);
        assert_eq!(a.facts["module.version"], serde_json::json!(1));
    }

    #[test]
    fn repeated_records_resolve_every_fact_before_sharing() {
        use serde_json::json;
        let meta = BundleMeta::new("0.1.0");
        let env = json!({});
        let mut modules: Vec<_> = [8, 8, 16, 16]
            .into_iter()
            .enumerate()
            .map(|(cycle, n)| {
                let mut m = measured_module(json!({"threads": n}), "1.1.0");
                m.module.id = ModuleId::new("unit.settings").unwrap();
                m.cycle = cycle as u32;
                m
            })
            .collect();
        let keys = |_: &ModuleId| vec!["threads".into()];
        let mut independent = modules.clone();
        for m in &mut independent {
            assert!(
                attach_comparability_records(std::slice::from_mut(m), &meta, &env, &keys)
                    .is_empty()
            );
        }
        assert!(attach_comparability_records(&mut modules, &meta, &env, &keys).is_empty());
        assert_eq!(
            serde_json::to_vec(&modules).unwrap(),
            serde_json::to_vec(&independent).unwrap()
        );

        let shared = |i: usize, j: usize| {
            std::ptr::eq(
                &modules[i].context[COMPARABILITY_CONTEXT_KEY],
                &modules[j].context[COMPARABILITY_CONTEXT_KEY],
            )
        };
        assert!(shared(0, 1) && !shared(1, 2) && shared(2, 3));
        for m in &modules {
            let record = bound_comparability_record(m, &meta, &env).unwrap().unwrap();
            assert_eq!(record.facts["threads"], m.context["threads"]);
        }
        modules[0].context["threads"] = json!(1);
        modules[2].context[COMPARABILITY_CONTEXT_KEY]["facts"]["threads"] = json!(1);
        for i in [0, 2] {
            assert!(matches!(
                bound_comparability_record(&modules[i], &meta, &env),
                Err(ComparabilityRecordError::FingerprintMismatch)
            ));
            assert!(bound_comparability_record(&modules[i + 1], &meta, &env)
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn context_sharing_has_a_bounded_lookback_even_for_unchecked_input() {
        use serde_json::json;
        for width in [1, 16, 17, 32] {
            let row = module(json!({"settings": [1,2]}));
            let mut previous = vec![row.clone(); width];
            for m in &mut previous[1..] {
                m.module.version = "other".to_string();
            }
            let mut current = row.clone();
            current.cycle = 1;
            current.share_repeated_context(&mut previous);
            assert_eq!(
                std::ptr::eq(
                    &previous[0].context["settings"],
                    &current.context["settings"]
                ),
                width <= 16
            );
            assert_eq!(current.context, row.context);
            assert_eq!(previous[0], row);
        }
    }

    #[test]
    fn attached_fingerprints_are_verified_and_never_overwrite_context() {
        let meta = BundleMeta::new("0.1.0");
        let environment = serde_json::json!({ "platform": { "architecture": "x86_64" } });
        let mut modules = vec![measured_module(
            serde_json::json!({ "threads": 8 }),
            "1.1.0",
        )];
        let missing = attach_comparability_records(&mut modules, &meta, &environment, &|_| {
            vec!["threads".into(), "platform.architecture".into()]
        });
        assert!(missing.is_empty(), "{missing:?}");
        let record = verified_comparability_record(&modules[0])
            .unwrap()
            .expect("record");
        assert_eq!(record.module_major, 1);

        modules[0].context[COMPARABILITY_CONTEXT_KEY]["facts"]["threads"] = serde_json::json!(16);
        assert!(matches!(
            verified_comparability_record(&modules[0]),
            Err(ComparabilityRecordError::FingerprintMismatch)
        ));

        let planted = serde_json::json!({ "owner": "module" });
        let mut collision = vec![measured_module(
            serde_json::json!({ (COMPARABILITY_CONTEXT_KEY): planted.clone() }),
            "1.1.0",
        )];
        let missing = attach_comparability_records(&mut collision, &meta, &environment, &|_| {
            vec!["threads".into()]
        });
        assert_eq!(collision[0].context[COMPARABILITY_CONTEXT_KEY], planted);
        assert_eq!(
            missing,
            vec!["cpu.mixed/reserved_context_collision".to_string()]
        );
    }

    #[test]
    fn every_missing_fact_is_reported_before_a_record_is_attached() {
        let meta = BundleMeta::new("0.1.0");
        let mut modules = vec![measured_module(serde_json::json!({}), "1.1.0")];
        let missing =
            attach_comparability_records(&mut modules, &meta, &serde_json::json!({}), &|_| {
                vec!["alpha".into(), "beta".into()]
            });
        assert_eq!(
            missing,
            vec!["cpu.mixed/alpha".to_string(), "cpu.mixed/beta".to_string()]
        );
        assert!(!modules[0].context.contains_key(COMPARABILITY_CONTEXT_KEY));
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {

    #[test]
    fn the_build_hash_is_this_executable_and_is_stable() {
        use sha2::{Digest, Sha256};
        let meta = BundleMeta::new("0.1.0-test");
        let hash = meta
            .agent_build_hash
            .clone()
            .expect("the test binary is readable, so a hash must be produced");
        assert!(hash.starts_with("sha256:"), "{hash}");
        assert_eq!(meta.reported_executable_hash(), Some(hash.as_str()));

        // It must be the hash of *this* executable, not an arbitrary constant.
        // A second build can replace the test executable while the tests
        // run. On Linux the pathname may even name a different file.
        #[cfg(target_os = "linux")]
        let bytes = std::fs::read("/proc/self/exe").expect("read self");
        #[cfg(not(target_os = "linux"))]
        let bytes =
            std::fs::read(std::env::current_exe().expect("current_exe")).expect("read self");
        assert_eq!(
            hash,
            format!("sha256:{}", hex::encode(Sha256::digest(&bytes)))
        );

        // Cached, so a second bundle in the same process agrees without
        // re-reading nine megabytes.
        assert_eq!(BundleMeta::new("0.1.0-test").agent_build_hash, Some(hash));
    }

    #[test]
    fn a_bundle_written_before_the_build_hash_existed_still_deserialises() {
        // `#[serde(default)]`: an older bundle simply has no such field, and it
        // must read back as absent rather than failing the whole parse - the
        // bundles are the source of truth and must outlive the schema.
        let mut value = serde_json::to_value(BundleMeta::new("0.1.0-test")).expect("ser");
        value
            .as_object_mut()
            .expect("object")
            .remove("agent_build_hash");
        let restored: BundleMeta = serde_json::from_value(value).expect("older bundle must parse");
        assert_eq!(restored.agent_build_hash, None);
        assert_eq!(restored.reported_executable_hash(), None);
    }

    #[test]
    fn malformed_or_unprefixed_claims_are_preserved_but_never_displayed() {
        let mut meta = BundleMeta::new("0.1.0-test");
        for value in [
            "0".repeat(64),
            format!("sha256:{}", "A".repeat(64)),
            format!("sha256:{}", "g".repeat(64)),
            format!("sha256:{}", "0".repeat(63)),
            format!("sha256:{}\n", "a".repeat(64)),
        ] {
            meta.agent_build_hash = Some(value.clone());
            assert_eq!(meta.reported_executable_hash(), None);
            assert_eq!(
                serde_json::to_value(&meta).unwrap()["agent_build_hash"],
                value
            );
        }
    }

    #[test]
    fn cgroup_interval_time_is_a_subset_of_the_run_clock() {
        let mut b = crate::evidence::io_tests::endurance_bundle(2);
        b.run.duration_ms = 1000;
        b.telemetry.samples = 4;
        for (elapsed_usec, valid) in [
            (0, false),
            (1, false),
            (2, true),
            (1_000_999, true),
            (1_001_000, false),
            (u64::MAX, false),
        ] {
            b.telemetry.cgroup_cpu = Some(CgroupCpuSummary {
                intervals: 2,
                elapsed_usec,
                usage_usec: 2_000_000,
                periods: None,
                throttled_periods: None,
                throttled_usec: None,
            });
            assert_eq!(b.telemetry_consistent(), valid, "{elapsed_usec}");
        }
    }

    #[test]
    fn system_peaks_need_readings_for_their_own_field() {
        use darcbench_inventory::TelemetrySnapshot;
        use darcbench_protocol::events::ProcfsReadings;
        let mut b = crate::evidence::io_tests::endurance_bundle(2);
        let windows = std::mem::take(&mut b.telemetry.cycle_windows);
        b.telemetry = TelemetrySummary::from_samples(&[
            TelemetrySnapshot {
                procfs: Some(ProcfsReadings {
                    load1: true,
                    memory: false,
                    swap: false,
                }),
                load1: 1.25,
                ..Default::default()
            },
            TelemetrySnapshot {
                procfs: Some(ProcfsReadings {
                    load1: false,
                    memory: false,
                    swap: true,
                }),
                swap_used_bytes: 2048,
                ..Default::default()
            },
        ]);
        b.telemetry.cycle_windows = windows;
        let counts = b.telemetry.procfs_samples.unwrap();
        assert_eq!(
            counts,
            ProcfsSamples {
                load1: 1,
                memory: 0,
                swap: 1
            }
        );
        assert!(b.telemetry_consistent());
        for invalid in [
            ProcfsSamples { load1: 0, ..counts },
            ProcfsSamples { swap: 0, ..counts },
            ProcfsSamples {
                memory: 3,
                ..counts
            },
        ] {
            b.telemetry.procfs_samples = Some(invalid);
            assert!(!b.telemetry_consistent());
        }
        b.telemetry.procfs_samples = Some(counts);
        b.telemetry.mem_used_bytes_max = 1024;
        assert!(!b.telemetry_consistent());
    }

    #[test]
    fn cpu_summary_is_bounded_by_its_counter_coverage() {
        use darcbench_inventory::TelemetrySnapshot;
        let mut b = crate::evidence::io_tests::endurance_bundle(2);
        let measured = TelemetrySnapshot {
            cpu_busy_pct: 80.0,
            cpu_external_busy_pct: 70.0,
            cpu_steal_pct: 10.0,
            cpu_iowait_pct: 10.0,
            ..Default::default()
        };
        let windows = std::mem::take(&mut b.telemetry.cycle_windows);
        b.telemetry = TelemetrySummary::from_samples(&[measured, TelemetrySnapshot::default()]);
        b.telemetry.cycle_windows = windows;
        assert!(b.telemetry_consistent());
        // A peak can exceed the mean but cannot exceed the total over
        // all observed intervals. A missing interval adds no capacity.
        for case in [
            "negative", "sum", "mean", "peak", "coverage", "residual", "empty",
        ] {
            let mut bad = b.clone();
            let t = &mut bad.telemetry;
            match case {
                "negative" => t.cpu_busy_pct_mean = -1.0,
                "sum" => t.cpu_iowait_pct_mean = 60.0,
                "mean" => t.cpu_steal_pct_mean = 11.0,
                "peak" => t.cpu_steal_pct_max = 10.001,
                "coverage" => t.cpu_external_samples = Some(0),
                "residual" => t.cpu_external_busy_pct_max = 80.001,
                "empty" => {
                    t.cpu_samples = Some(0);
                    t.cpu_external_samples = Some(0);
                    t.cpu_external_busy_pct_max = 0.0;
                }
                _ => unreachable!(),
            }
            assert!(!bad.telemetry_consistent(), "{case}");
        }
    }

    #[test]
    fn an_unreadable_proc_stat_does_not_dilute_the_cpu_summary() {
        use darcbench_inventory::TelemetrySnapshot;
        let measured = TelemetrySnapshot {
            cpu_busy_pct: 86.0,
            cpu_external_busy_pct: 40.0,
            cpu_steal_pct: 10.0,
            cpu_iowait_pct: 4.0,
            load1: 8.0,
            ..Default::default()
        };
        // What `sample()` produces when `/proc/stat` cannot be read: the CPU
        // fields are placeholders and the snapshot says so.
        let unmeasured = TelemetrySnapshot {
            cpu_unavailable: true,
            load1: 8.0,
            ..Default::default()
        };

        let all = TelemetrySummary::from_samples(&[measured.clone(), unmeasured]);
        let only_measured = TelemetrySummary::from_samples(std::slice::from_ref(&measured));
        assert_eq!(
            all.cpu_busy_pct_mean, only_measured.cpu_busy_pct_mean,
            "a tick nobody measured must not halve the mean"
        );
        assert_eq!(
            all.cpu_external_busy_pct_max, 40.0,
            "the peak that justifies a degraded verdict must survive"
        );
        assert_eq!(all.samples, 2, "the sample count still counts every tick");
        // load1 comes from its own file and is unaffected by /proc/stat.
        assert_eq!(all.load1_max, 8.0);
    }

    #[test]
    fn cgroup_usage_uses_observed_microseconds_and_preserves_partial_evidence() {
        use darcbench_inventory::TelemetrySnapshot;
        use darcbench_protocol::events::CgroupCpuInterval;
        let first = TelemetrySnapshot {
            cgroup_cpu: Some(CgroupCpuInterval {
                elapsed_usec: 1_000,
                usage_usec: 3_000,
                periods: Some(10),
                throttled_periods: Some(3),
                throttled_usec: Some(600),
            }),
            ..Default::default()
        };
        let second = TelemetrySnapshot {
            cgroup_cpu: Some(CgroupCpuInterval {
                elapsed_usec: 2_000,
                usage_usec: 2_000,
                periods: Some(20),
                throttled_periods: Some(4),
                throttled_usec: None,
            }),
            cpu_external_unavailable: true,
            cpu_external_busy_pct: 90.0,
            ..Default::default()
        };
        let summary = TelemetrySummary::from_samples(&[
            first,
            second,
            TelemetrySnapshot {
                cpu_unavailable: true,
                ..Default::default()
            },
        ]);
        assert_eq!(summary.samples, 3);
        assert_eq!(summary.cpu_samples, Some(2));
        assert_eq!(summary.cpu_external_samples, Some(1));
        assert_eq!(summary.cpu_external_busy_pct_max, 0.0);
        let counters = summary.cgroup_cpu.unwrap();
        assert_eq!(
            (
                counters.intervals,
                counters.elapsed_usec,
                counters.usage_usec
            ),
            (2, 3000, 5000)
        );
        assert_eq!(counters.throttled_periods, Some(7));
        assert_eq!(counters.periods, Some(30));
        assert_eq!(counters.throttled_usec, None);
    }

    #[test]
    fn a_run_with_no_readable_cpu_tick_still_canonicalises() {
        use darcbench_inventory::TelemetrySnapshot;
        let summary = TelemetrySummary::from_samples(&[TelemetrySnapshot {
            cpu_unavailable: true,
            ..Default::default()
        }]);
        // `fold(NEG_INFINITY, max)` over an empty set would put `-inf` here,
        // and DCJ/1 refuses to canonicalise a non-finite number - so the
        // bundle could not be signed at all.
        assert!(summary.cpu_external_busy_pct_max.is_finite());
        assert!(summary.cpu_steal_pct_max.is_finite());
        assert!(summary.cpu_busy_pct_mean.is_finite());
        assert!(crate::canonical::canonical_json(&summary).is_ok());
    }
    use super::*;
    use darcbench_inventory::TelemetrySnapshot;
    use darcbench_protocol::VerdictReason;

    fn sample_bundle() -> Bundle {
        let now = darcbench_protocol::Timestamp::now();
        let inventory = Inventory::collect();
        Bundle {
            meta: BundleMeta::new("0.1.0-test"),
            run: RunRecord {
                workload_profile: None,
                cycle_target_minutes: None,
                run_id: RunId::try_new().expect("id"),
                profile: Profile::Quick,
                state: RunState::Completed,
                started_at: now,
                finished_at: now,
                duration_ms: 42,
                modules: vec![],
                environment_digest: inventory.performance_digest(),
                events_digest: "sha256:0".into(),
                event_count: 3,
                stopped_because: None,
                guards_not_enforced: vec![],
                comparability_not_recorded: vec![],
            },
            environment: inventory,
            modules: vec![],
            scores: darcbench_scoring::ScoringModel::current().score_run(Profile::Quick, &[]),
            verdict: Verdict {
                state: ResultState::Local,
                reasons: vec![VerdictReason::CustomProfile],
                validator_version: "0.1.0".into(),
            },
            telemetry: TelemetrySummary::default(),
            sustained_diagnosis: None,
            signature: None,
        }
    }

    #[test]
    fn cycle_coordinates_must_follow_the_observed_series() {
        let mut b = sample_bundle();
        b.run.cycle_target_minutes = Some(2);
        b.telemetry.samples = 10;
        b.telemetry.cycle_windows = vec![
            CycleWindow {
                cycle: 0,
                start: 0,
                end: 4,
            },
            CycleWindow {
                cycle: 1,
                start: 4,
                end: 10,
            },
        ];
        assert!(b.telemetry_consistent());
        for invalid in [
            CycleWindow {
                cycle: 1,
                start: 3,
                end: 9,
            },
            CycleWindow {
                cycle: 1,
                start: 6,
                end: 5,
            },
            CycleWindow {
                cycle: 1,
                start: 4,
                end: 11,
            },
            CycleWindow {
                cycle: 0,
                start: 4,
                end: 10,
            },
            CycleWindow {
                cycle: 2,
                start: 4,
                end: 10,
            },
        ] {
            let mut other = b.clone();
            other.telemetry.cycle_windows[1] = invalid;
            assert!(!other.telemetry_consistent());
        }
        b.telemetry.cpu_samples = Some(8);
        b.telemetry.cpu_external_samples = Some(9);
        assert!(!b.telemetry_consistent());
        b.telemetry.cpu_external_samples = Some(6);
        assert!(b.telemetry_consistent());
        b.telemetry.cpu_critical_margin_samples = Some(4);
        assert!(!b.telemetry_consistent());
        b.telemetry.cpu_critical_margin_c_min = Some(2.0);
        assert!(b.telemetry_consistent());
        b.run.cycle_target_minutes = None;
        assert!(!b.telemetry_consistent());
    }

    #[test]
    fn a_completed_current_run_cannot_reach_a_reported_sensor_limit() {
        let mut b = crate::evidence::io_tests::endurance_bundle(2);
        b.telemetry.samples = 1;
        b.telemetry.cpu_temp_c_max = Some(95.0);
        b.telemetry.cpu_critical_margin_samples = Some(1);
        b.telemetry.cpu_critical_margin_c_min = Some(0.1);
        assert!(b.telemetry_consistent());
        b.telemetry.cpu_critical_margin_c_min = Some(0.0);
        assert!(!b.telemetry_consistent());
        b.run.state = RunState::Cancelled;
        assert!(b.telemetry_consistent());
        b.run.state = RunState::Completed;
        b.run.workload_profile = None;
        assert!(b.telemetry_consistent());
    }

    #[test]
    fn streamed_documents_match_the_original_dcj_bytes_and_signatures() {
        use crate::canonical::canonical_json;
        use crate::diagnosis::{SustainedCause, SustainedDiagnosis};
        let key = AgentKey::generate().unwrap();
        let mut b = crate::evidence::io_tests::endurance_bundle(3);
        b.modules[0].context.insert(
            "nested".into(),
            serde_json::json!({
                "z": [{"β": -0.0, "a": 1.5e-120}, null], "": ["一", true, u64::MAX],
            }),
        );
        for diagnosis in [
            None,
            Some(SustainedDiagnosis {
                cause: SustainedCause::Sustained,
                explanation: "multi-cycle".into(),
                evidence: Default::default(),
            }),
        ] {
            b.sustained_diagnosis = diagnosis;
            b.signature = None;
            for signed in [false, true] {
                if signed {
                    b.sign(&key).unwrap();
                }
                assert_eq!(
                    b.pretty_json_len().unwrap(),
                    serde_json::to_vec_pretty(&b).unwrap().len() as u64
                );
                // Independent reference for the original darcbench.bundle/1
                // payload, including null for an absent sustained diagnosis.
                let original = serde_json::json!({
                    "meta": b.meta, "run": b.run, "environment": b.environment,
                    "modules": b.modules, "scores": b.scores, "verdict": b.verdict,
                    "telemetry": b.telemetry, "sustained_diagnosis": b.sustained_diagnosis,
                });
                assert_eq!(
                    b.canonical_document(Document::SigningPayload).unwrap(),
                    canonical_json(&original).unwrap()
                );
                assert_eq!(
                    b.canonical_document(Document::FullBundle).unwrap(),
                    canonical_json(&b).unwrap()
                );
                if b.environment.has_private_mount_data() {
                    assert!(!signed);
                    assert!(b.redacted_json().unwrap().is_none());
                } else {
                    let previous = serde_json::to_vec(&serde_json::to_value(&b).unwrap()).unwrap();
                    assert_eq!(b.redacted_json().unwrap(), Some(previous));
                }
                let expected = darcbench_inventory::redact::with_legacy_mounts(|| {
                    crate::canonical::canonical_digest(&b).unwrap()
                });
                assert_eq!(b.digest().unwrap(), expected);
                if let Some(sig) = &b.signature {
                    assert_eq!(&key.sign(&original).unwrap(), sig);
                    crate::signing::verify(&original, sig).unwrap();
                }
            }
        }
    }

    #[test]
    fn bundle_roundtrips_through_json() {
        let bundle = sample_bundle();
        let text = serde_json::to_string(&bundle).expect("ser");
        let back: Bundle = serde_json::from_str(&text).expect("de");
        assert_eq!(back.run.run_id, bundle.run.run_id);
        assert_eq!(back.meta.schema, BUNDLE_SCHEMA_VERSION);
    }

    #[test]
    fn signing_covers_everything_except_the_signature() {
        let key = AgentKey::generate().expect("keygen");
        let mut bundle = sample_bundle();
        bundle.sign(&key).expect("sign");
        bundle.verify_signature().expect("verify");

        // Mutating any covered field must break the signature.
        let mut tampered = bundle.clone();
        tampered.run.duration_ms = 999_999;
        assert!(tampered.verify_signature().is_err());

        let mut rescored = bundle.clone();
        rescored.scores.total = Some(999_999.0);
        assert!(rescored.verify_signature().is_err());

        let mut reverdicted = bundle.clone();
        reverdicted.verdict.state = ResultState::Official;
        assert!(reverdicted.verify_signature().is_err());
    }

    #[test]
    fn signature_survives_a_disk_roundtrip() {
        // Regression test for the float canonicalisation hazard documented in
        // `crate::canonical`: without correctly-rounding float parsing, the
        // bundle read back from disk differs from the one written by one ULP
        // and fails its own signature check.
        let key = AgentKey::generate().expect("keygen");
        let mut bundle = sample_bundle();
        // Values with full f64 precision, of the kind a real throughput
        // measurement produces.
        bundle.scores.total = Some(1234.5678901234567);
        bundle.scores.stability_score = 987.6543210987654;
        bundle.telemetry.cpu_busy_pct_mean = 99.98765432109876;
        bundle.sign(&key).expect("sign");

        let text = serde_json::to_string(&bundle).expect("write");
        let reloaded: Bundle = serde_json::from_str(&text).expect("read");

        assert_eq!(
            reloaded.scores.total, bundle.scores.total,
            "float changed across the disk trip"
        );
        reloaded
            .verify_signature()
            .expect("a bundle must verify after being written and read back");
        assert_eq!(reloaded.digest().expect("d"), bundle.digest().expect("d"));
    }

    #[test]
    fn historical_service_output_can_be_verified_but_not_reexported() {
        let mut bundle = sample_bundle();
        let key = AgentKey::generate().unwrap();
        let error = "precondition not met: the container started and then exited with status exited (0) after 1s, so nothing was measured. It said: private-marker";
        bundle.modules.push(
            serde_json::from_value(serde_json::json!({
                "module": {"id": "database.cache", "version": "2.2.0"},
                "status": "failed", "duration_ms": 1,
                "started_at": bundle.run.started_at, "finished_at": bundle.run.finished_at,
                "metrics": [], "error": error
            }))
            .unwrap(),
        );
        bundle.sign(&key).unwrap();
        let digest = bundle.digest().unwrap();
        assert!(bundle.has_private_diagnostic());
        assert!(bundle.redacted_json().unwrap().is_none());
        assert_eq!(bundle.modules[0].error.as_deref(), Some(error));
        assert_eq!(bundle.digest().unwrap(), digest);
        bundle.verify_signature().unwrap();
        bundle.modules[0].error = Some("engine version query failed with exit code 1".into());
        assert!(!bundle.has_private_diagnostic());
        assert!(bundle.verify_signature().is_err());
    }

    #[test]
    fn recognises_historical_failure_templates_inside_cleanup_errors() {
        for (module, message) in [
            ("database.oltp", "so nothing was measured. It said: private-marker"),
            ("database.cache", "docker is installed but its daemon did not answer: private-marker"),
            ("deployment.container", "docker failed to start the container: private-marker"),
            ("wordpress.site", "the fixture was not imported, so the site is not the one this module measures: private-marker"),
            ("wordpress.site", "2 and 5, or reported checksum private-marker against abc"),
        ] {
            let wrapped = format!("workload failed: {message}. Cleanup was not confirmed.");
            assert!(legacy_container_diagnostic(module, &wrapped));
            assert!(!legacy_container_diagnostic("cpu.mixed", &wrapped));
        }
        let preload = format!(
            "docker failed to start the container: preload wordpress@sha256:{} on the local runtime before running this module. Automatic downloads are disabled",
            "a".repeat(64)
        );
        for unsafe_name in ["private-marker", "wordpress/private", "wordpress extra"] {
            assert!(legacy_container_diagnostic(
                "wordpress.site",
                &preload.replace("wordpress", unsafe_name)
            ));
        }
        for safe in [
            preload.as_str(),
            "docker could not launch the container. detached launch failed with exit code 125",
            "WP-CLI did not return a unique valid fixture receipt.",
        ] {
            assert!(!legacy_container_diagnostic("wordpress.site", safe));
        }
    }

    #[test]
    fn an_unsigned_bundle_fails_verification() {
        assert!(sample_bundle().verify_signature().is_err());
    }

    #[test]
    fn new_signatures_are_private_under_every_output_policy_and_detect_mount_tampering() {
        use darcbench_inventory::redact::{with_legacy_mounts, with_policy, RedactionPolicy};
        let key = AgentKey::generate().expect("keygen");
        let mut bundle = sample_bundle();
        // The host running the test can have an adapter with a private name.
        bundle.environment.network.interfaces.clear();
        bundle.environment.network.primary_interface = None;
        assert!(!bundle.environment.has_private_mount_data());
        bundle
            .environment
            .storage
            .mounts
            .push(darcbench_inventory::storage::Mount {
                source: "//alice@example.com/secret".into(),
                target: "/home/alice/test".into(),
                fstype: "cifs".into(),
                options: vec!["ro".into(), "username=alice".into()],
                network_backed: true,
            });
        assert!(bundle.environment.has_private_mount_data());
        assert!(
            with_policy(RedactionPolicy::Reveal, || bundle.redacted_json())
                .unwrap()
                .is_none()
        );
        with_legacy_mounts(|| bundle.sign(&key)).expect("sign");
        assert!(!bundle.environment.has_private_mount_data());
        let safe = serde_json::to_string(&bundle).expect("serialize");
        assert!(!safe.contains("alice"));
        assert_eq!(
            with_legacy_mounts(|| serde_json::to_string(&bundle)).expect("legacy"),
            safe
        );
        with_policy(RedactionPolicy::Reveal, || {
            assert_eq!(serde_json::to_string(&bundle).expect("local"), safe);
            let json = bundle.redacted_json().unwrap().unwrap();
            assert!(!std::str::from_utf8(&json).unwrap().contains("alice"));
            Bundle::from_json(&json)
                .unwrap()
                .verify_signature()
                .unwrap();
            bundle.verify_signature().expect("verify");
        });
        let mut reloaded: Bundle = serde_json::from_str(&safe).expect("read");
        reloaded.verify_signature().expect("round trip");
        reloaded
            .environment
            .storage
            .mounts
            .last_mut()
            .expect("mount")
            .options
            .push("username=bob".into());
        assert!(reloaded.verify_signature().is_err());
        assert_ne!(
            reloaded.digest().expect("digest"),
            bundle.digest().expect("digest")
        );
    }

    #[test]
    fn a_new_signature_never_covers_an_interface_name_with_a_hardware_address() {
        use darcbench_inventory::{network::Interface, redact::with_legacy_mounts, Sensitive};
        let key = AgentKey::generate().expect("keygen");
        let mut bundle = sample_bundle();
        let network = &mut bundle.environment.network;
        network.interfaces = [("enp1s0", 100, "5d"), ("enx001a2b3c4d5e", 2500, "5e")]
            .map(|(name, speed, last)| Interface {
                name: name.into(),
                speed_mbps: Some(speed),
                mtu: Some(1500),
                operstate: "up".into(),
                virtual_device: false,
                mac: Sensitive::new(format!("00:1a:2b:3c:4d:{last}")),
            })
            .into();
        network.primary_interface = Some("enx001a2b3c4d5e".into());
        let digest = bundle.environment.performance_digest();
        // The event stream shows the inventory before it is signed.
        let streamed = serde_json::to_value(&bundle.environment).expect("event");

        with_legacy_mounts(|| bundle.sign(&key)).expect("sign");
        assert!(!bundle.environment.has_private_mount_data());
        let text = with_legacy_mounts(|| serde_json::to_string(&bundle)).expect("bytes");
        assert!(!text.contains("1a2b3c4d5e") && !text.contains("1a:2b"));
        let reloaded = Bundle::from_json(text.as_bytes()).expect("read");
        reloaded.verify_signature().expect("signature");
        assert_eq!(
            serde_json::to_value(&reloaded.environment).expect("signed"),
            streamed
        );
        // The digest still finds the speed of the primary link by name.
        assert_eq!(reloaded.environment.performance_digest(), digest);
        let mut other = reloaded;
        other.environment.network.interfaces[1].speed_mbps = Some(100);
        assert_ne!(other.environment.performance_digest(), digest);
    }

    #[test]
    fn historical_mounts_reconstruct_original_signed_bytes_only_for_local_verification() {
        use darcbench_inventory::redact::with_legacy_mounts;
        let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/2026-08");
        let mut count = 0;
        let mut hardware_names = 0;
        for entry in std::fs::read_dir(corpus).expect("corpus") {
            let path = entry.expect("entry").path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let bytes = std::fs::read(path).expect("read");
            let original: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            let bundle = Bundle::from_json(&bytes).expect("bundle");
            assert!(bundle.environment.has_private_mount_data());
            bundle.verify_signature().expect("signature");
            let rebuilt = with_legacy_mounts(|| serde_json::to_value(&bundle)).expect("historical");
            assert_eq!(rebuilt, original);
            assert_eq!(
                bundle.digest().expect("digest"),
                crate::canonical::canonical_digest(&original).expect("original digest")
            );
            let restored: Bundle = serde_json::from_value(rebuilt).expect("restored");
            restored.verify_signature().expect("restored signature");
            let public: Bundle =
                serde_json::from_value(serde_json::to_value(&bundle).expect("redacted"))
                    .expect("public");
            assert!(!public.environment.has_private_mount_data());
            // Two hosts signed a USB adapter named after its own address.
            let text = serde_json::to_string(&public).expect("public");
            for name in original["environment"]["network"]["interfaces"]
                .as_array()
                .expect("interfaces")
                .iter()
                .filter_map(|i| i["name"].as_str()?.strip_prefix("enx"))
            {
                assert!(!text.contains(name));
                hardware_names += 1;
            }
            assert_eq!(
                public.environment.performance_digest(),
                bundle.environment.performance_digest()
            );
            // A redacted copy is no longer the original evidence. Upload and
            // download paths must refuse it instead of advertising its signature.
            assert!(public.verify_signature().is_err());
            count += 1;
        }
        assert_eq!(count, 6);
        assert_eq!(hardware_names, 2);
    }

    #[test]
    fn local_state_never_exceeds_self_reported() {
        let mut bundle = sample_bundle();
        assert_eq!(bundle.local_result_state(), ResultState::Local);

        let key = AgentKey::generate().expect("keygen");
        bundle.sign(&key).expect("sign");
        assert_eq!(bundle.local_result_state(), ResultState::SelfReported);
        assert!(!bundle.local_result_state().is_rankable());

        // Even a bundle that claims Official locally cannot earn it.
        bundle.verdict.state = ResultState::Invalid;
        assert_eq!(bundle.local_result_state(), ResultState::Invalid);
    }

    #[test]
    fn digest_is_stable_and_sensitive() {
        let bundle = sample_bundle();
        assert_eq!(bundle.digest().expect("d"), bundle.digest().expect("d"));
        let mut other = bundle.clone();
        other.run.event_count += 1;
        assert_ne!(bundle.digest().expect("d"), other.digest().expect("d"));
    }

    #[test]
    fn telemetry_summary_from_empty_series_is_zeroed_not_nan() {
        let summary = TelemetrySummary::from_samples(&[]);
        assert_eq!(summary.samples, 0);
        assert!(summary.cpu_busy_pct_mean.is_finite());
        assert!(summary.cpu_steal_pct_max.is_finite());
        assert!(summary.frequency_drop().is_none());
    }

    #[test]
    fn core_only_summary_retains_alarms_and_preserves_legacy_bytes() {
        let legacy = serde_json::to_value(TelemetrySummary::default()).unwrap();
        assert!(legacy.get("cpu_core_coverage").is_none());
        let restored: TelemetrySummary = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), legacy);
        let reading = |alarm, at_max| TelemetrySnapshot {
            cpu_temp_c: Some(51.0),
            cpu_critical_margin_c: Some(45.0),
            cpu_core_coverage: Some(darcbench_protocol::events::CoreCoverage {
                channels: 12,
                alarm,
                at_max,
            }),
            ..Default::default()
        };
        let summary = TelemetrySummary::from_samples(&[reading(true, false), reading(false, true)]);
        let evidence = summary.cpu_core_coverage.unwrap();
        assert_eq!(evidence.channels, 12);
        assert!(evidence.alarm && evidence.at_max);
    }

    #[test]
    fn telemetry_summary_computes_means_and_maxima() {
        let samples = vec![
            TelemetrySnapshot {
                cpu_busy_pct: 50.0,
                cpu_steal_pct: 1.0,
                load1: 1.0,
                mem_used_bytes: 100,
                cpu_freq_mhz: Some(3800.0),
                cpu_temp_c: Some(50.0),
                cpu_critical_margin_c: Some(3.0),
                cpu_critical_margin_partial: true,
                ..Default::default()
            },
            TelemetrySnapshot {
                cpu_busy_pct: 90.0,
                cpu_steal_pct: 9.0,
                load1: 4.0,
                mem_used_bytes: 300,
                cpu_freq_mhz: Some(2850.0),
                cpu_temp_c: Some(72.0),
                cpu_critical_margin_c: Some(16.0),
                ..Default::default()
            },
        ];
        let s = TelemetrySummary::from_samples(&samples);
        assert_eq!(s.samples, 2);
        assert!((s.cpu_busy_pct_mean - 70.0).abs() < 1e-9);
        assert!((s.cpu_steal_pct_max - 9.0).abs() < 1e-9);
        assert_eq!(s.load1_max, 4.0);
        assert_eq!(s.mem_used_bytes_max, 300);
        assert_eq!(s.cpu_temp_c_max, Some(72.0));
        assert_eq!(s.cpu_critical_margin_c_min, Some(3.0));
        assert_eq!(s.cpu_critical_margin_samples, Some(2));
        assert!(s.cpu_critical_margin_partial);
        // 3800 -> 2850 MHz is a 25% drop: the classic throttling signature.
        let drop = s.frequency_drop().expect("drop");
        assert!((drop - 0.25).abs() < 1e-9, "expected 25% drop, got {drop}");
    }

    #[test]
    fn bundle_records_the_build_profile() {
        let meta = BundleMeta::new("0.1.0");
        assert!(meta.build_profile == "debug" || meta.build_profile == "release");
        assert!(meta.build_target.contains(std::env::consts::ARCH));
    }
}
