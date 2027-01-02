//! The standalone run index: SQLite over the bundles on disk.
//!
//! # What this is, and what it is not
//!
//! [ADR-0005](../../../docs/adr/0005-database-and-storage.md) is explicit about
//! the hierarchy: *"Bundles are the source of truth in both modes. A database is
//! an index over them, never the only copy."* Nothing here is authoritative.
//! Every row can be rebuilt from `<state>/runs/<run_id>/bundle.json` by
//! [`RunIndex::reconcile`], and a corrupt or deleted database costs a rebuild,
//! not a result.
//!
//! That hierarchy is why the index is allowed to fail quietly. A run that
//! completed, scored and signed has done its job; failing it afterwards because
//! an index write went wrong would destroy a real measurement to protect a
//! cache of it.
//!
//! # Why a database at all
//!
//! Phase 1 listed runs by scanning the directory and parsing every
//! `bundle.json` in full - a complete inventory, every metric and every
//! per-repetition sample - to read four fields. That is fine into the hundreds
//! and hopeless for the fleet views Phase 7 wants. It also could not answer the
//! question Phase 2 is actually for: *how does this run compare with that one*,
//! metric by metric, without opening both bundles.
//!
//! # Retention
//!
//! Pruning is an explicit command, never a background sweep, and it refuses to
//! delete `Invalid` runs. `docs/DATA-MODEL.md`: *"Invalid results are kept.
//! Deleting them would hide evidence, and the reason a run failed is often more
//! informative than the run succeeding would have been."*

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use darcbench_protocol::metrics::Direction;
use darcbench_protocol::{ResultState, RunId};
use darcbench_report::{effective_comparability_record, Bundle};
use rusqlite::{Connection, OptionalExtension};

mod history;
mod recordings;

pub(crate) use history::HistoryCursor;
use recordings::{CheckedRun, RecordingInfo, Source};

// Changing this prefix invalidates older projections lazily. The schema
// remains usable across upgrades and downgrades.
const CHECKED_IDENTITY: &str = "sig1:";
pub(crate) const HISTORY_PAGE_LIMIT: usize = 200;

/// Schema version, stored in SQLite's own `user_version` pragma.
///
/// A database written by a newer agent is not opened by an older one: the
/// alternative is an older binary silently reading columns that have since
/// changed meaning. Rebuilding from the bundles is cheap, so refusing is
/// affordable in a way that guessing is not.
const SCHEMA_VERSION: i64 = 7;
/// SQLite file identifier for DARCBench's disposable local index.
const APPLICATION_ID: i64 = 0x4441_5243;

/// File name under the state directory. Sibling of `runs/`, not inside it, so
/// the run directories stay exactly what the on-disk layout documents.
pub(crate) const INDEX_FILE: &str = "index.db";

#[derive(Debug, thiserror::Error)]
pub(crate) enum IndexError {
    #[error("the saved history is unavailable")]
    HistoryUnavailable,
    #[error("run index: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("run index: {0}")]
    Io(#[from] std::io::Error),
    #[error("refusing to change an unrecognised database at {0}")]
    ForeignDatabase(PathBuf),
    #[error(
        "run index: {unreadable} row(s) could not be read, so the retention window cannot be \
         computed from a complete list. Nothing was deleted. The index is rebuilt from the \
         bundles at every start, so restarting the agent and retrying is the fix."
    )]
    PartialView { unreadable: usize },
    #[error(
        "run index at {path} was written by a newer agent (schema {found}, this build \
         understands {expected}). Delete it to have this agent rebuild it from the bundles, \
         which remain the source of truth."
    )]
    FutureSchema {
        path: PathBuf,
        found: i64,
        expected: i64,
    },
}

/// One row of the run list: everything `darcbench status` and
/// `GET /api/v1/runs` need, without opening a bundle.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IndexedRun {
    pub(crate) run_id: String,
    pub(crate) profile: String,
    pub(crate) workload_profile: Option<String>,
    pub(crate) cycle_target_minutes: Option<u32>,
    pub(crate) build_profile: String,
    pub(crate) uncalibrated: bool,
    /// Lifecycle state as recorded in the bundle: `Completed`, `Cancelled`,
    /// `Failed`. Carried because a run stopped by the watchdog and a run that
    /// finished are different facts, and reporting every historical run as
    /// "completed" would erase exactly the distinction `stopped_because` exists
    /// to preserve.
    pub(crate) run_state: String,
    /// Why the run stopped early, when it did.
    pub(crate) stopped_because: Option<String>,
    pub(crate) result_state: ResultState,
    pub(crate) started_at: darcbench_protocol::Timestamp,
    pub(crate) finished_at: darcbench_protocol::Timestamp,
    pub(crate) progress: f64,
    pub(crate) duration_ms: u64,
    pub(crate) total_score: Option<f64>,
    pub(crate) total_is_standard: bool,
    pub(crate) scoring_model: String,
    pub(crate) agent_version: String,
    pub(crate) build_target: String,
    /// Populated only from a freshly signature-checked bundle during pair
    /// comparison. The local history cache cannot supply this claim.
    pub(crate) agent_build_hash: Option<String>,
    /// Digest of the machine's performance-relevant inventory. Two runs that
    /// share it were taken on what looks like the same machine, which is the
    /// precondition for comparing them at all.
    pub(crate) environment_digest: String,
    pub(crate) bundle_digest: String,
    bundle_identity: Option<String>,
    pub(crate) modules: Vec<String>,
}

impl IndexedRun {
    /// A cheap freshness check for list readers. Never authorizes an
    /// operation on the underlying evidence.
    pub(crate) fn matches_file(&self, metadata: &std::fs::Metadata) -> bool {
        self.bundle_identity.is_some() && self.bundle_identity == metadata_identity(metadata)
    }

    /// Shared CLI and API projection of a freshly verified comparison side.
    pub(crate) fn comparison_summary(&self) -> serde_json::Value {
        serde_json::json!({
            "run_id": self.run_id,
            "profile": self.profile,
            "workload_profile": self.workload_profile,
            "cycle_target_minutes": self.cycle_target_minutes,
            "uncalibrated": self.uncalibrated,
            "finished_at": self.finished_at,
            "total_score": self.total_score,
            "total_is_standard": self.total_is_standard,
            "scoring_model": self.scoring_model,
            "agent_build_hash": self.agent_build_hash,
            "result_state": self.result_state,
        })
    }
}

/// One metric compared across two runs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MetricDelta {
    pub(crate) module: String,
    pub(crate) metric_key: String,
    pub(crate) unit: String,
    pub(crate) baseline: f64,
    pub(crate) candidate: f64,
    /// Direction-adjusted quotient. Interpret only when change_available
    /// permits it. A doubled fsync latency has a quotient of 0.5.
    pub(crate) ratio: f64,
}

impl MetricDelta {
    pub(crate) fn is_web_latency(&self) -> bool {
        self.module == "web.static" && self.metric_key.starts_with("latency.")
    }
}

/// An open-loop offer can differ even when the signed *fraction* of
/// keep-alive capacity is identical. Keep the observed range per window.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct WebOffer {
    pub(crate) offered_rate_per_s: f64,
    pub(crate) load_share: f64,
    pub(crate) successes_min: u64,
    pub(crate) successes_max: u64,
}

impl WebOffer {
    fn from_module(module: &darcbench_protocol::metrics::ModuleResult) -> Option<Self> {
        let load = darcbench_report::web_latency_diagnostics(module)?;
        let counts = load.repetitions.iter().map(|window| window.completed);
        Some(Self {
            offered_rate_per_s: load.offered_rate_per_s,
            load_share: load.load_share,
            successes_min: counts.clone().min()?,
            successes_max: counts.max()?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub(crate) struct WebLatencyPair {
    pub(crate) baseline: Option<WebOffer>,
    pub(crate) candidate: Option<WebOffer>,
}

impl WebLatencyPair {
    pub(crate) fn same_offer(&self) -> bool {
        matches!((&self.baseline, &self.candidate), (Some(a), Some(b))
            if a.offered_rate_per_s == b.offered_rate_per_s && a.load_share == b.load_share)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ComparisonScope {
    SameHost,
    CrossHost,
}

/// The result of comparing two runs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Comparison {
    pub(crate) baseline: IndexedRun,
    pub(crate) candidate: IndexedRun,
    pub(crate) metrics: Vec<MetricDelta>,
    pub(crate) web_latency: WebLatencyPair,
    /// Present only for the CLI's explicit two-directory comparison.
    pub(crate) recordings: BTreeMap<&'static str, RecordingInfo>,
    /// Metrics present in one run and not the other, named rather than dropped.
    ///
    /// A comparison that silently ignores what it could not line up looks
    /// complete while describing a subset, and the usual cause - a module that
    /// failed, or a version whose metric set changed - is the more interesting
    /// finding.
    pub(crate) unmatched: Vec<String>,
    /// True only when both runs pass every comparison check. The raw
    /// measurements remain available even when this is false.
    pub(crate) comparable: bool,
    pub(crate) comparability_status: ComparabilityStatus,
    pub(crate) incomparable_reasons: Vec<String>,
    pub(crate) comparability_unknown_reasons: Vec<String>,
}

impl Comparison {
    pub(crate) fn change_available(&self, metric: &MetricDelta) -> bool {
        self.comparable && (!metric.is_web_latency() || self.web_latency.same_offer())
    }

    /// Shared by the terminal's JSON output and the read-only dashboard.
    pub(crate) fn metric_summaries(&self) -> Vec<serde_json::Value> {
        self.metrics
            .iter()
            .map(|d| {
                serde_json::json!({
                    "module": d.module,
                    "metric_key": d.metric_key,
                    "unit": d.unit,
                    "baseline": d.baseline,
                    "candidate": d.candidate,
                    "ratio": d.ratio,
                    "change_available": self.change_available(d),
                })
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComparabilityStatus {
    Comparable,
    Incomparable,
    Unknown,
}

impl ComparabilityStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Comparable => "comparable",
            Self::Incomparable => "incomparable",
            Self::Unknown => "unknown",
        }
    }
}

/// What a prune would do, or did.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PruneOutcome {
    pub(crate) removed: Vec<String>,
    /// Runs for which cleanup failed. An index failure after successful
    /// removal also appears in `removed`, reflecting the filesystem outcome.
    ///
    /// Collected rather than raised, because a prune that stops on the first
    /// failure has already deleted everything before it and then reports only
    /// the error - leaving the operator with no record of what went and no way
    /// to reconstruct it. One unreadable directory must not cost the account of
    /// the other 199.
    pub(crate) failed: Vec<(String, String)>,
    /// Runs the policy selected but that are retained anyway because they are
    /// `Invalid`.
    pub(crate) retained_as_evidence: Vec<String>,
    pub(crate) bytes_freed: u64,
}

/// Which runs a prune may remove.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RetentionPolicy {
    /// Remove runs that finished more than this many days ago.
    pub(crate) older_than_days: Option<u32>,
    /// Keep at most this many runs, newest first.
    pub(crate) keep_last: Option<usize>,
}

impl RetentionPolicy {
    /// True when the policy would select nothing, whatever is on disk.
    ///
    /// A prune with no policy deleting everything would be the worst possible
    /// default for a command whose mistakes are not recoverable.
    pub(crate) fn is_empty(&self) -> bool {
        self.older_than_days.is_none() && self.keep_last.is_none()
    }

    /// True when the policy would select *every* run.
    ///
    /// `--keep-last 0` and `--older-than-days 0` are each one keystroke from a
    /// sensible value and each mean "delete all of it". Given that this
    /// operation has no undo, they get the same refusal an absent policy does
    /// rather than being honoured as an unusually decisive instruction.
    pub(crate) fn selects_everything(&self) -> bool {
        self.keep_last == Some(0) || self.older_than_days == Some(0)
    }
}

pub(crate) struct RunIndex {
    /// `None` only for [`RunIndex::unavailable`].
    connection: Option<Mutex<Connection>>,
    path: PathBuf,
}

impl std::fmt::Debug for RunIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunIndex")
            .field("path", &self.path)
            .finish()
    }
}

impl RunIndex {
    /// Opens - creating and migrating if needed - the index at `path`.
    pub(crate) fn open(path: PathBuf) -> Result<Self, IndexError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match crate::config::new_private_file(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                crate::config::validate_regular_file(&path).map_err(std::io::Error::other)?;
            }
            Err(e) => return Err(e.into()),
        }
        let connection = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        Self::prepare(&connection, &path)?;
        Ok(Self {
            connection: Some(Mutex::new(connection)),
            path,
        })
    }

    /// A status poll during a run must never create or migrate an index,
    /// start a checkpoint, or inspect bundle contents. A missing cache is
    /// allowed. Read only the version this binary understands fully.
    pub(crate) fn cached_runs(path: PathBuf, limit: usize) -> Result<Vec<IndexedRun>, IndexError> {
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        crate::config::validate_regular_file(&path).map_err(std::io::Error::other)?;
        if metadata.len() == 0 {
            return Ok(Vec::new());
        }
        let connection = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(std::time::Duration::ZERO)?;
        if Self::inspect_schema(&connection, &path, false)? != SCHEMA_VERSION {
            return Ok(Vec::new());
        }
        let mut rows = Self {
            connection: Some(Mutex::new(connection)),
            path,
        }
        .list(limit)?;
        // Do not open bundles during a measurement. Scores from earlier
        // caches must wait for the first idle signature check.
        for row in &mut rows {
            if !row
                .bundle_identity
                .as_deref()
                .is_some_and(|id| id.starts_with(CHECKED_IDENTITY))
            {
                row.total_score = None;
                row.total_is_standard = false;
            }
        }
        Ok(rows)
    }

    /// An index that exists only for the life of the process.
    ///
    /// Used by the tests, and as the fallback when the on-disk index cannot be
    /// opened: a degraded agent that can still list the runs it executed itself
    /// is better than one that refuses to start.
    pub(crate) fn in_memory() -> Result<Self, IndexError> {
        let connection = Connection::open_in_memory()?;
        let path = PathBuf::from(":memory:");
        Self::prepare(&connection, &path)?;
        Ok(Self {
            connection: Some(Mutex::new(connection)),
            path,
        })
    }

    /// An index that answers "nothing" to everything.
    ///
    /// The last resort when SQLite cannot be used at all. Every read path
    /// already treats an empty index as "no history recorded", so this needs no
    /// special handling anywhere else - which is the point: a benchmark must
    /// still run on a host where the index will not open.
    pub(crate) fn unavailable() -> Self {
        Self {
            connection: None,
            path: PathBuf::from("<unavailable>"),
        }
    }

    /// The open connection, or `None` when there is no usable index.
    ///
    /// A poisoned mutex is also `None`: it means another thread panicked
    /// mid-write, and the bundles - which are the source of truth - are
    /// unaffected, so the honest answer is that the index cannot serve this
    /// call rather than a panic in a second thread.
    fn connection(&self) -> Option<std::sync::MutexGuard<'_, Connection>> {
        self.connection.as_ref()?.lock().ok()
    }

    /// Check identity *before* changing journal mode, migrating or uninstalling.
    /// Older agents wrote user_version alone. For those files require the
    /// legacy run, category and metric tables and their identifying columns.
    fn inspect_schema(
        connection: &Connection,
        path: &Path,
        allow_empty: bool,
    ) -> Result<i64, IndexError> {
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let id: i64 = connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let unrecognised = || IndexError::ForeignDatabase(path.to_path_buf());
        if id != 0 && id != APPLICATION_ID {
            return Err(unrecognised());
        }
        if version > SCHEMA_VERSION {
            return Err(IndexError::FutureSchema {
                path: path.to_path_buf(),
                found: version,
                expected: SCHEMA_VERSION,
            });
        }
        let mut schema = connection
            .prepare("SELECT type, name FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'")?;
        let mut tables = Vec::new();
        for entry in schema.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (kind, name) = entry?;
            match (kind.as_str(), name.as_str()) {
                ("index", "runs_by_finish" | "runs_by_machine") => {}
                ("table", "runs" | "metrics" | "categories" | "module_comparability") => {
                    tables.push(name)
                }
                _ => return Err(unrecognised()),
            }
        }
        if allow_empty && version == 0 && id == 0 && tables.is_empty() {
            return Ok(0);
        }
        if version <= 0
            || (version >= 5 && id != APPLICATION_ID)
            || tables.len() != if version >= 4 { 4 } else { 3 }
        {
            return Err(unrecognised());
        }
        for query in [
            "SELECT run_id, environment_digest, bundle_digest, scoring_model FROM runs LIMIT 0",
            "SELECT run_id, module, metric_key, direction FROM metrics LIMIT 0",
            "SELECT run_id, key, score, weight FROM categories LIMIT 0",
        ] {
            connection.prepare(query).map_err(|_| unrecognised())?;
        }
        if version >= 4 {
            connection
                .prepare(
                    "SELECT run_id, fingerprint, module_major FROM module_comparability LIMIT 0",
                )
                .map_err(|_| unrecognised())?;
        }
        Ok(version)
    }

    pub(crate) fn inspect_for_removal(path: &Path) -> Result<(), IndexError> {
        let connection = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        Self::inspect_schema(&connection, path, false)?;
        Ok(())
    }

    fn prepare(connection: &Connection, path: &Path) -> Result<(), IndexError> {
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::inspect_schema(connection, path, true)?;
        // WAL so a `serve` process writing a run does not block a `status`
        // command reading one. `NORMAL` rather than `FULL`: the bundles are the
        // durable copy, and an index that loses its last write to a power cut
        // is repaired by `reconcile` on the next start.
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        // Two processes share this file by design - a `serve` recording a run
        // while a CLI reads one - and WAL only removes *reader*-writer
        // contention. Every CLI read command is a writer, because it reconciles
        // first. Without a busy handler SQLite returns SQLITE_BUSY immediately,
        // and since index writes are deliberately best-effort that failure is
        // silent: the run just never appears in the history. Five seconds is far
        // longer than any write here takes and far shorter than a human waits.
        // Take the writer lock and check again in the same transaction that
        // changes both the tables and their version. A racing reader must
        // never see an empty schema with the old version.
        let transaction = rusqlite::Transaction::new_unchecked(
            connection,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let version = Self::inspect_schema(&transaction, path, true)?;
        if version == SCHEMA_VERSION {
            transaction.commit()?;
            return Ok(());
        }
        if version > 0 {
            // Migration is a rebuild. Everything here is derived from the
            // bundles, so dropping and re-reconciling is both the simplest
            // migration and the one that cannot produce a half-converted row -
            // and it costs a directory scan on one startup. A real `ALTER
            // TABLE` path becomes worth writing when the index holds something
            // the bundles do not, which is never, by design.
            transaction.execute_batch(
                "DROP TABLE IF EXISTS metrics;
                 DROP TABLE IF EXISTS categories;
                 DROP TABLE IF EXISTS module_comparability;
                 DROP TABLE IF EXISTS runs;",
            )?;
        }

        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS runs (
                 run_id             TEXT PRIMARY KEY,
                 profile            TEXT NOT NULL,
                 workload_profile   TEXT,
                 cycle_target_minutes INTEGER,
                 progress           REAL NOT NULL CHECK (progress BETWEEN 0 AND 1),
                 run_state          TEXT NOT NULL,
                 result_state       TEXT NOT NULL,
                 started_at         TEXT NOT NULL,
                 finished_at        TEXT NOT NULL,
                 duration_ms        INTEGER NOT NULL,
                 total_score        REAL,
                 total_is_standard  INTEGER NOT NULL,
                 scoring_model      TEXT NOT NULL,
                 uncalibrated       INTEGER NOT NULL,
                 agent_version      TEXT NOT NULL,
                 build_target       TEXT NOT NULL,
                 build_profile      TEXT NOT NULL,
                 environment_digest TEXT NOT NULL,
                 bundle_digest      TEXT NOT NULL,
                 modules            TEXT NOT NULL,
                 stopped_because    TEXT,
                 -- NULL means the source needs to be read on the next scan.
                 bundle_identity    TEXT
             );
             CREATE INDEX IF NOT EXISTS runs_by_finish ON runs (finished_at DESC, run_id ASC);
             CREATE INDEX IF NOT EXISTS runs_by_machine ON runs (environment_digest);
             CREATE TABLE IF NOT EXISTS metrics (
                 run_id     TEXT NOT NULL REFERENCES runs(run_id) ON DELETE CASCADE,
                 module     TEXT NOT NULL,
                 cycle      INTEGER NOT NULL,
                 metric_key TEXT NOT NULL,
                 value      REAL NOT NULL,
                 unit       TEXT NOT NULL,
                 direction  TEXT NOT NULL,
                 cv         REAL,
                 samples    INTEGER NOT NULL,
                 PRIMARY KEY (run_id, module, cycle, metric_key)
             );
             CREATE TABLE IF NOT EXISTS categories (
                 run_id TEXT NOT NULL REFERENCES runs(run_id) ON DELETE CASCADE,
                 key    TEXT NOT NULL,
                 label  TEXT NOT NULL,
                 score  REAL NOT NULL,
                 weight REAL NOT NULL,
                 -- Comma-separated module ids that produced this category, as
                 -- the score card publishes them. Stored so a comparison can
                 -- see that two same-named categories were computed from
                 -- different workloads without opening either bundle.
                 modules TEXT NOT NULL DEFAULT '',
                 PRIMARY KEY (run_id, key)
             );
             CREATE TABLE IF NOT EXISTS module_comparability (
                 run_id       TEXT NOT NULL REFERENCES runs(run_id) ON DELETE CASCADE,
                 module       TEXT NOT NULL,
                 cycle        INTEGER NOT NULL,
                 schema       TEXT NOT NULL,
                 module_major INTEGER NOT NULL,
                 fingerprint  TEXT NOT NULL,
                 facts        TEXT NOT NULL,
                 PRIMARY KEY (run_id, module, cycle)
             );",
        )?;
        transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.commit()?;
        Ok(())
    }

    /// Indexes a bundle, replacing any previous row for this run. Returns
    /// false if the cache was unavailable and no row could be committed.
    ///
    /// Replacing rather than refusing, because a rescore under a new model
    /// produces a new bundle for a run that already exists, and the index has
    /// to follow the file rather than argue with it.
    pub(crate) fn record(
        &self,
        bundle: &Bundle,
        published: Option<&std::fs::Metadata>,
    ) -> Result<bool, IndexError> {
        let identity = published.and_then(metadata_identity);
        self.project(
            bundle,
            identity.as_deref(),
            bundle.verdict.state,
            bundle.verify_signature().is_ok(),
        )
    }

    // The persistent history mirrors the file for reconciliation and
    // retention. The temporary comparison index uses the independent
    // verdict while keeping the original bytes, signature and digest.
    fn project(
        &self,
        bundle: &Bundle,
        source: Option<&str>,
        result_state: ResultState,
        signature_verified: bool,
    ) -> Result<bool, IndexError> {
        if source.is_some() && !signature_verified {
            return Err(std::io::Error::other("cannot index an unverified bundle").into());
        }
        // A missing or poisoned index is not a failed run: the bundle is
        // already on disk, and `reconcile` picks it up on the next start.
        let Some(mut connection) = self.connection() else {
            return Ok(false);
        };
        let transaction = connection.transaction()?;
        let model = darcbench_scoring::ScoringModel::current();
        let run_id = bundle.run.run_id.as_str();
        let digest = bundle.digest().unwrap_or_default();
        let environment = bundle.comparison_environment();
        let modules: Vec<String> = bundle
            .run
            .modules
            .iter()
            .map(|m| format!("{}@{}", m.id, m.version))
            .collect();

        let cycle = bundle.telemetry.cycle_windows.last().map_or_else(
            || bundle.modules.iter().map(|m| m.cycle).max().unwrap_or(0),
            |window| window.cycle,
        );
        let progress = crate::runner::cycle_progress(&bundle.modules, modules.len(), cycle);
        let display_scores = bundle.source_allows_scores() && result_state != ResultState::Invalid;
        transaction.execute(
            "INSERT OR REPLACE INTO runs (
                 run_id, profile, run_state, result_state, started_at, finished_at, duration_ms,
                 total_score, total_is_standard, scoring_model, uncalibrated, agent_version,
                 build_target, build_profile, environment_digest, bundle_digest, modules,
                 stopped_because,
                 bundle_identity, workload_profile, cycle_target_minutes, progress
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                       ?17, ?18, ?19, ?20, ?21, ?22)",
            rusqlite::params![
                run_id,
                bundle.run.profile.as_str(),
                format!("{:?}", bundle.run.state),
                result_state_key(result_state),
                bundle.run.started_at.to_rfc3339(),
                bundle.run.finished_at.to_rfc3339(),
                bundle.run.duration_ms,
                bundle.scores.total.filter(|_| display_scores),
                display_scores && bundle.scores.total_is_standard,
                bundle.scores.scoring_model,
                bundle.scores.uncalibrated,
                bundle.meta.agent_version,
                bundle.meta.build_target,
                bundle.meta.build_profile,
                bundle.run.environment_digest,
                digest,
                serde_json::to_string(&modules).unwrap_or_else(|_| "[]".into()),
                bundle.run.stopped_because,
                source,
                bundle.run.workload_profile.map(|profile| profile.as_str()),
                bundle.run.cycle_target_minutes,
                progress,
            ],
        )?;

        // Rewritten wholesale rather than merged: a replaced bundle may have
        // fewer metrics than the one before it, and leaving the difference
        // behind would invent measurements the run does not contain.
        transaction.execute("DELETE FROM metrics WHERE run_id = ?1", [run_id])?;
        transaction.execute("DELETE FROM categories WHERE run_id = ?1", [run_id])?;
        transaction.execute(
            "DELETE FROM module_comparability WHERE run_id = ?1",
            [run_id],
        )?;

        for module in &bundle.modules {
            if signature_verified {
                if let Ok(Some(record)) =
                    effective_comparability_record(module, &bundle.meta, &environment)
                {
                    transaction.execute(
                        "INSERT OR REPLACE INTO module_comparability
                         (run_id, module, cycle, schema, module_major, fingerprint, facts)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        rusqlite::params![
                            run_id,
                            module.module.id.as_str(),
                            module.cycle,
                            record.schema,
                            record.module_major as i64,
                            record.fingerprint,
                            serde_json::to_string(&record.facts).unwrap_or_else(|_| "{}".into()),
                        ],
                    )?;
                }
            }
            for metric in &module.metrics {
                transaction.execute(
                    "INSERT OR REPLACE INTO metrics
                     (run_id, module, cycle, metric_key, value, unit, direction, cv, samples)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        run_id,
                        module.module.id.as_str(),
                        module.cycle,
                        metric.key,
                        metric.value,
                        metric.unit,
                        direction_key(anchor_direction(
                            &model,
                            module.module.id.as_str(),
                            &metric.key,
                            metric.direction,
                        )),
                        metric.summary.cv,
                        metric.summary.n as i64,
                    ],
                )?;
            }
        }
        for category in &bundle.scores.categories {
            transaction.execute(
                "INSERT OR REPLACE INTO categories (run_id, key, label, score, weight, modules)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    run_id,
                    format!("{:?}", category.key),
                    category.label,
                    category.score,
                    category.weight,
                    category.modules.join(","),
                ],
            )?;
        }
        transaction.commit()?;
        Ok(true)
    }

    /// The most recent runs, newest first.
    pub(crate) fn list(&self, limit: usize) -> Result<Vec<IndexedRun>, IndexError> {
        Ok(self.list_rows(limit)?.0)
    }

    /// The most recent runs, plus how many rows could not be read.
    ///
    /// `list` drops an unreadable row, which is right for a history someone is
    /// looking at: one bad row should not blank the page. It is wrong for
    /// anything that *acts* on position in the result, because a dropped row
    /// silently shifts everything after it - `prune` selecting by index into
    /// this list would then keep one run fewer than `--keep-last` asked for,
    /// and deleting a benchmark result is not undoable.
    ///
    /// So the count is returned rather than discarded, and callers that cannot
    /// tolerate a partial view check it. No row can fail to convert against the
    /// current schema; the asymmetry is removed anyway, because "no trigger
    /// exists today" is not a property that survives a schema change.
    fn list_rows(&self, limit: usize) -> Result<(Vec<IndexedRun>, usize), IndexError> {
        let Some(connection) = self.connection() else {
            return Ok((Vec::new(), 0));
        };
        let mut statement = connection.prepare(&format!(
            "SELECT {COLUMNS} FROM runs ORDER BY finished_at DESC, run_id ASC LIMIT ?1"
        ))?;
        let rows = statement.query_map([limit as i64], row_to_run)?;
        let mut runs = Vec::new();
        let mut unreadable = 0usize;
        for row in rows {
            match row {
                Ok(run) => runs.push(run),
                Err(_) => unreadable += 1,
            }
        }
        Ok((runs, unreadable))
    }

    pub(crate) fn get(&self, run_id: &str) -> Result<Option<IndexedRun>, IndexError> {
        let Some(connection) = self.connection() else {
            return Ok(None);
        };
        let mut statement =
            connection.prepare(&format!("SELECT {COLUMNS} FROM runs WHERE run_id = ?1"))?;
        Ok(statement.query_row([run_id], row_to_run).optional()?)
    }

    pub(crate) fn count(&self) -> Result<usize, IndexError> {
        let Some(connection) = self.connection() else {
            return Ok(0);
        };
        let count: i64 = connection.query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }

    /// A comparison makes a claim about the signed workload and measurements.
    /// Reconstruct just this pair, independent of cached mtime or mutable rows.
    pub(crate) fn compare_saved(
        runs: &Path,
        baseline: &RunId,
        candidate: &RunId,
    ) -> Result<Option<Comparison>, IndexError> {
        Self::compare_saved_with_scope(runs, baseline, candidate, ComparisonScope::SameHost)
    }

    pub(crate) fn compare_saved_with_scope(
        runs: &Path,
        baseline: &RunId,
        candidate: &RunId,
        scope: ComparisonScope,
    ) -> Result<Option<Comparison>, IndexError> {
        if !runs.try_exists()? {
            return Ok(None);
        }
        crate::config::validate_directory(runs, true).map_err(std::io::Error::other)?;
        Self::compare_inputs(
            [baseline, candidate].map(|id| Source::Saved(runs, id)),
            scope,
        )
    }

    pub(crate) fn compare_recordings(
        baseline: &Path,
        candidate: &Path,
        scope: ComparisonScope,
    ) -> Result<Comparison, IndexError> {
        Self::compare_inputs([baseline, candidate].map(Source::Recording), scope)?
            .ok_or_else(|| std::io::Error::other("missing recording in comparison").into())
    }

    fn compare_inputs(
        inputs: [Source<'_>; 2],
        scope: ComparisonScope,
    ) -> Result<Option<Comparison>, IndexError> {
        let pair = Self::in_memory()?;
        let mut ids = [String::new(), String::new()];
        let mut recordings = BTreeMap::new();
        let mut problems = Vec::new();
        let mut unknown = Vec::new();
        let mut baseline_executable = None;
        let mut candidate_executable = None;
        let mut baseline_paths = std::collections::BTreeMap::new();
        let mut web_latency = WebLatencyPair::default();
        for (i, (side, source)) in ["baseline", "candidate"]
            .into_iter()
            .zip(inputs)
            .enumerate()
        {
            let Some(CheckedRun {
                bundle,
                validation,
                recording,
            }) = source.read(side)?
            else {
                return Ok(None);
            };
            ids[i] = bundle.run.run_id.as_str().to_owned();
            if let Some(info) = recording {
                // Two independent exports could use one ID for different data.
                // Never let the second projection replace the first in SQLite.
                if i == 1 && ids[0] == ids[1] {
                    return Err(std::io::Error::other(
                        "recordings must have distinct signed run IDs",
                    )
                    .into());
                }
                recordings.insert(side, info);
            }
            if validation.signature_valid != Some(true) {
                return Err(
                    std::io::Error::other(format!("the {side} signature is invalid")).into(),
                );
            }
            let executable = bundle.meta.reported_executable_hash().map(str::to_owned);
            if executable.is_none() {
                unknown.push(format!("The {side} lacks a valid agent executable hash."));
            }
            if side == "baseline" {
                baseline_executable = executable;
            } else {
                candidate_executable = executable;
            }
            if validation.evidence.is_err()
                || validation.recomputation_matched != Some(true)
                || validation.verdict.state == ResultState::Invalid
            {
                problems.push(format!("The {side} failed independent validation."));
            } else if let Ok(counts) = validation.evidence {
                comparison_evidence_gaps(side, &counts, &mut problems, &mut unknown);
                if !bundle.run.comparability_not_recorded.is_empty() {
                    unknown.push(format!("The {side} lists unrecorded comparison facts."));
                }
            }
            if bundle
                .modules
                .iter()
                .any(|m| m.status != darcbench_protocol::metrics::ModuleStatus::Completed)
            {
                problems.push(format!(
                    "The {side} includes degraded or incomplete modules."
                ));
            }
            if bundle.verdict.state == ResultState::Invalid
                && validation.verdict.state != ResultState::Invalid
            {
                problems.push(format!("The {side} was marked invalid at the source."));
            }
            // A completed module can exceed the independent variance limit.
            // Use the verifier's reasons even if the signed verdict omitted them.
            if validation.verdict.state != ResultState::Invalid {
                problems.extend(comparison_validation_gaps(
                    side,
                    bundle.run.profile,
                    &validation.verdict.reasons,
                ));
            }
            if validation.evidence.is_ok() {
                for module in bundle.modules.iter().filter(|m| m.cycle == 0) {
                    if let Some(load) = WebOffer::from_module(module) {
                        if side == "baseline" {
                            web_latency.baseline = Some(load);
                        } else {
                            web_latency.candidate = Some(load);
                        }
                    }
                    for (key, routes) in darcbench_report::measured_network_paths(module) {
                        let Some(routes) = routes else {
                            unknown.push(format!(
                                "The {side} mixes responding endpoints or IP families for network.transfer/{key}."
                            ));
                            continue;
                        };
                        let identity = (module.module.version.clone(), key);
                        if side == "baseline" {
                            baseline_paths.insert(identity, routes);
                        } else if baseline_paths
                            .get(&identity)
                            .is_some_and(|first| *first != routes)
                        {
                            problems.push(format!(
                                "The measured endpoints or IP families differ for network.transfer/{key}."
                            ));
                        }
                    }
                }
            }
            pair.project(
                &bundle,
                None,
                validation.verdict.state,
                validation.signature_valid == Some(true),
            )?;
        }
        let [baseline, candidate] = ids;
        let mut comparison = pair.compare_scoped(&baseline, &candidate, scope)?;
        if let Some(view) = &mut comparison {
            view.recordings = recordings;
            if matches!((&baseline_executable, &candidate_executable), (Some(a), Some(b)) if a != b)
            {
                problems.push("The signed agent executable hashes differ.".into());
            }
            view.baseline.agent_build_hash = baseline_executable;
            view.candidate.agent_build_hash = candidate_executable;
            view.web_latency = web_latency;
            if !unknown.is_empty() {
                view.comparable = false;
                if view.comparability_status == ComparabilityStatus::Comparable {
                    view.comparability_status = ComparabilityStatus::Unknown;
                }
                view.comparability_unknown_reasons.extend(unknown);
            }
            if !problems.is_empty() {
                view.comparable = false;
                view.comparability_status = ComparabilityStatus::Incomparable;
                view.incomparable_reasons.extend(problems);
            }
        }
        Ok(comparison)
    }

    #[cfg(test)]
    fn compare(
        &self,
        baseline_id: &str,
        candidate_id: &str,
    ) -> Result<Option<Comparison>, IndexError> {
        self.compare_scoped(baseline_id, candidate_id, ComparisonScope::SameHost)
    }

    /// Compares two indexed runs metric by metric.
    ///
    /// Only cycle 0 is compared. An endurance run's later cycles measure a
    /// machine that has been under load for an hour, and lining cycle 7 of one
    /// run up against cycle 2 of another would compare two different questions;
    /// what a *cycling* run retained is already its own published number.
    fn compare_scoped(
        &self,
        baseline_id: &str,
        candidate_id: &str,
        scope: ComparisonScope,
    ) -> Result<Option<Comparison>, IndexError> {
        let (Some(baseline), Some(candidate)) = (self.get(baseline_id)?, self.get(candidate_id)?)
        else {
            return Ok(None);
        };

        let baseline_metrics = self.metrics_of(baseline_id)?;
        let candidate_metrics = self.metrics_of(candidate_id)?;

        let mut metrics = Vec::new();
        let mut unmatched = Vec::new();
        let mut incomparable_reasons = comparability_gaps(&baseline, &candidate, scope);
        let mut comparability_unknown_reasons = Vec::new();
        if !baseline_metrics.keys().eq(candidate_metrics.keys()) {
            incomparable_reasons.push("The two runs measured different sets of metrics.".into());
        }
        for (key, left) in &baseline_metrics {
            let Some(right) = candidate_metrics.get(key) else {
                unmatched.push(format!("{key} (baseline only)"));
                continue;
            };
            if left.unit != right.unit || left.direction != right.direction {
                unmatched.push(format!("{key} (different units or directions)"));
                incomparable_reasons.push(format!("{key} changed its unit or direction."));
                continue;
            }
            // A ratio needs both sides positive: a zero baseline has no
            // multiple, and a negative value is not a measurement.
            if left.value <= 0.0 || right.value <= 0.0 {
                unmatched.push(format!("{key} (not a positive measurement in both runs)"));
                continue;
            }
            let ratio = match left.direction {
                Direction::HigherIsBetter => right.value / left.value,
                Direction::LowerIsBetter => left.value / right.value,
            };
            if !ratio.is_finite() || ratio <= 0.0 {
                unmatched.push(format!(
                    "{key} (ratio is outside the positive finite range)"
                ));
                continue;
            }
            metrics.push(MetricDelta {
                module: left.module.clone(),
                metric_key: left.metric_key.clone(),
                unit: left.unit.clone(),
                baseline: left.value,
                candidate: right.value,
                ratio,
            });
        }
        for key in candidate_metrics.keys() {
            if !baseline_metrics.contains_key(key) {
                unmatched.push(format!("{key} (candidate only)"));
            }
        }
        unmatched.sort();

        if metrics.is_empty() {
            comparability_unknown_reasons
                .push("No shared positive measurements are available.".into());
        } else if !unmatched.is_empty() && incomparable_reasons.is_empty() {
            comparability_unknown_reasons.push("Some measurements have no usable ratio.".into());
        }
        // A category computed from different workloads is not the same
        // measurement, however identical the two machines are. The Web category
        // is the live case: `php.runtime` is scored into it and only exists on a
        // host with PHP installed, so two `web` runs on one machine can produce
        // Web scores from different baskets. Reported alongside the other
        // reasons rather than as a separate concept, because the consequence is
        // the same - the numbers do not line up - and a caller that renders one
        // renders the other.
        let baseline_baskets = self.baskets_of(baseline_id)?;
        let candidate_baskets = self.baskets_of(candidate_id)?;
        if !baseline_baskets.keys().eq(candidate_baskets.keys()) {
            incomparable_reasons.push("The two runs report different sets of categories.".into());
        }
        for (key, before) in &baseline_baskets {
            let Some(after) = candidate_baskets.get(key) else {
                continue;
            };
            // An empty basket means the bundle predates the field, not that the
            // category was computed from no modules. Absence of the record is
            // not evidence of a difference, and reporting it as one would put
            // "computed from nothing" in front of an operator comparing a run
            // made last month with one made today - which is both false and the
            // most common comparison there is. The same discipline the rest of
            // this codebase applies to unmeasured facts.
            if before.is_empty() || after.is_empty() {
                comparability_unknown_reasons
                    .push(format!("The source modules of {key} are unrecorded."));
                continue;
            }
            if before == after {
                continue;
            }
            let named = |ids: &std::collections::BTreeSet<String>| {
                ids.iter().cloned().collect::<Vec<_>>().join(", ")
            };
            incomparable_reasons.push(format!(
                "the {key} category was computed from different modules: {} then {}",
                named(before),
                named(after),
            ));
        }

        let shared_modules: std::collections::BTreeSet<String> =
            metrics.iter().map(|metric| metric.module.clone()).collect();
        let baseline_versions = module_major_versions(&baseline.modules);
        let candidate_versions = module_major_versions(&candidate.modules);
        let baseline_comparability = self.comparability_of(baseline_id)?;
        let candidate_comparability = self.comparability_of(candidate_id)?;
        if !baseline_versions.keys().eq(candidate_versions.keys()) {
            incomparable_reasons.push("Different module sets were scheduled.".into());
        }
        for module in baseline_versions
            .keys()
            .chain(candidate_versions.keys())
            .collect::<std::collections::BTreeSet<_>>()
        {
            if !shared_modules.contains(module) {
                comparability_unknown_reasons
                    .push(format!("{module} has no shared usable measurement."));
            }
        }
        for module in shared_modules {
            match (
                baseline_versions.get(&module),
                candidate_versions.get(&module),
            ) {
                (Some(before), Some(after)) if before != after => {
                    incomparable_reasons.push(format!(
                        "{module} uses different workload major versions ({before} then {after})"
                    ));
                    continue;
                }
                (Some(_), Some(_)) => {}
                _ => {
                    comparability_unknown_reasons.push(format!(
                        "{module} does not record a parseable workload major version in both runs"
                    ));
                    continue;
                }
            }

            match (
                baseline_comparability.get(&module),
                candidate_comparability.get(&module),
            ) {
                (Some(before), Some(after)) if before.fingerprint == after.fingerprint => {}
                (Some(before), Some(after)) => {
                    let (changed, missing) = fact_gaps(&module, &before.facts, &after.facts);
                    if !missing.is_empty() {
                        comparability_unknown_reasons.push(format!(
                            "{module} lacks matching coverage for {}",
                            missing.join(", ")
                        ));
                    }
                    if !changed.is_empty() {
                        incomparable_reasons.push(format!(
                            "{module} has different signed facts for {}",
                            changed.join(", ")
                        ));
                    } else if missing.is_empty() {
                        incomparable_reasons
                            .push(format!("{module} has different signed fingerprints"));
                    }
                }
                _ => comparability_unknown_reasons.push(format!(
                    "{module} lacks a verified comparability fingerprint in one or both runs"
                )),
            }
        }

        let comparability_status = if incomparable_reasons.is_empty() {
            if comparability_unknown_reasons.is_empty() {
                ComparabilityStatus::Comparable
            } else {
                ComparabilityStatus::Unknown
            }
        } else {
            ComparabilityStatus::Incomparable
        };

        Ok(Some(Comparison {
            comparable: comparability_status == ComparabilityStatus::Comparable,
            web_latency: WebLatencyPair::default(),
            recordings: BTreeMap::new(),
            comparability_status,
            incomparable_reasons,
            comparability_unknown_reasons,
            baseline,
            candidate,
            metrics,
            unmatched,
        }))
    }

    /// Category baskets of one run, keyed by category.
    ///
    /// The module ids come back as a set rather than the stored string, because
    /// the question a comparison asks is which workloads differ, and ordering
    /// is an artefact of storage.
    fn baskets_of(
        &self,
        run_id: &str,
    ) -> Result<BTreeMap<String, std::collections::BTreeSet<String>>, IndexError> {
        let Some(connection) = self.connection() else {
            return Ok(BTreeMap::new());
        };
        let mut statement =
            connection.prepare("SELECT key, modules FROM categories WHERE run_id = ?1")?;
        let rows = statement.query_map([run_id], |row| {
            let key: String = row.get(0)?;
            let modules: String = row.get(1)?;
            Ok((key, modules))
        })?;
        Ok(rows
            .filter_map(Result::ok)
            .map(|(key, modules)| {
                (
                    key,
                    modules
                        .split(',')
                        .filter(|m| !m.is_empty())
                        .map(str::to_string)
                        .collect(),
                )
            })
            .collect())
    }

    /// Verified cycle-0 comparability records, keyed by module id.
    fn comparability_of(
        &self,
        run_id: &str,
    ) -> Result<BTreeMap<String, IndexedComparability>, IndexError> {
        let Some(connection) = self.connection() else {
            return Ok(BTreeMap::new());
        };
        let mut statement = connection.prepare(
            "SELECT module, fingerprint, facts FROM module_comparability
             WHERE run_id = ?1 AND cycle = 0",
        )?;
        let rows = statement.query_map([run_id], |row| {
            let facts: String = row.get(2)?;
            Ok(IndexedComparability {
                module: row.get(0)?,
                fingerprint: row.get(1)?,
                facts: serde_json::from_str(&facts).unwrap_or_default(),
            })
        })?;
        Ok(rows
            .filter_map(Result::ok)
            .map(|record| (record.module.clone(), record))
            .collect())
    }

    /// Cycle-0 metrics of one run, keyed `<module>/<metric_key>`.
    fn metrics_of(&self, run_id: &str) -> Result<BTreeMap<String, IndexedMetric>, IndexError> {
        let Some(connection) = self.connection() else {
            return Ok(BTreeMap::new());
        };
        let mut statement = connection.prepare(
            "SELECT module, metric_key, value, unit, direction FROM metrics
             WHERE run_id = ?1 AND cycle = 0",
        )?;
        let rows = statement.query_map([run_id], |row| {
            let module: String = row.get(0)?;
            let metric_key: String = row.get(1)?;
            let direction: String = row.get(4)?;
            Ok(IndexedMetric {
                module,
                metric_key,
                value: row.get(2)?,
                unit: row.get(3)?,
                direction: if direction == "lower_is_better" {
                    Direction::LowerIsBetter
                } else {
                    Direction::HigherIsBetter
                },
            })
        })?;
        Ok(rows
            .filter_map(Result::ok)
            .map(|m| (format!("{}/{}", m.module, m.metric_key), m))
            .collect())
    }

    /// Rebuilds the index from the bundles on disk.
    ///
    /// Runs at startup, and is what makes the database disposable: it indexes
    /// every bundle it does not already know about, and forgets every run whose
    /// directory has gone. Both halves matter - the first recovers from a
    /// crash or a deleted database, the second from somebody clearing space
    /// with `rm -rf`, which is a thing operators do and should not be punished
    /// for with a list full of runs that no longer exist.
    pub(crate) fn reconcile(&self, runs_dir: &Path) -> Result<ReconcileOutcome, IndexError> {
        let mut outcome = ReconcileOutcome::default();
        let mut unreadable = BTreeSet::new();
        let mut on_disk = BTreeSet::new();
        if runs_dir.try_exists()? {
            crate::config::validate_directory(runs_dir, true).map_err(std::io::Error::other)?;
            for entry in std::fs::read_dir(runs_dir)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.parse::<RunId>().is_ok() {
                    on_disk.insert(name);
                }
            }
        }

        // Read the cache once. Release the SQLite reader before opening
        // any evidence, and retain only the IDs and file stamps.
        let mut known = self.cached_identities(&mut outcome)?;
        let mut rejected = BTreeMap::new();
        for run_id in on_disk {
            let dir = runs_dir.join(&run_id);
            if crate::config::validate_directory(&dir, true).is_err() {
                unreadable.insert(run_id);
                continue;
            }
            let path = dir.join("bundle.json");
            let Some(identity) = file_identity(&path) else {
                match std::fs::symlink_metadata(&path) {
                    // Interrupted before publication. No committed file.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                    Ok(_) => {
                        unreadable.insert(run_id);
                    }
                }
                continue;
            };
            if known.get(&run_id).and_then(Option::as_ref) == Some(&identity) {
                known.remove(&run_id);
            } else if self.refresh(runs_dir, &run_id, &identity)? {
                known.remove(&run_id);
                outcome.indexed.push(run_id);
            } else {
                // Keep the original evidence intact. Remember the rejected
                // file so a large invalid bundle is parsed only once.
                rejected.insert(run_id.clone(), identity);
                unreadable.insert(run_id);
            }
        }

        // Only old rows for missing or unreadable bundles remain. A writer
        // absent from our initial snapshot never loses its newly added row.
        for run_id in known.into_keys() {
            // Re-checked against the filesystem rather than against the
            // snapshot taken at the top of this function. Indexing the bundles
            // above can take seconds on a large directory, and another process
            // finishing a run in that window would otherwise have its row
            // deleted by this one.
            let id = run_id.parse::<RunId>().map_err(std::io::Error::other)?;
            if let Some(identity) = crate::artifacts::bundle_metadata(runs_dir, &id)
                .as_ref()
                .and_then(metadata_identity)
            {
                if rejected.get(&run_id) != Some(&identity)
                    && self.refresh(runs_dir, &run_id, &identity)?
                {
                    unreadable.remove(&run_id);
                    outcome.indexed.push(run_id);
                    continue;
                }
                unreadable.insert(run_id.clone());
            }
            self.forget(&run_id)?;
            outcome.forgotten.push(run_id);
        }
        outcome.unreadable = unreadable.into_iter().collect();
        Ok(outcome)
    }

    /// Apply the same identity and signature checks on both passes. A
    /// successful read authenticates the stored claims. Only verification
    /// or comparison independently recomputes the measurements.
    fn refresh(&self, runs_dir: &Path, run_id: &str, identity: &str) -> Result<bool, IndexError> {
        let id = run_id.parse::<RunId>().map_err(std::io::Error::other)?;
        let Ok(bundle) = crate::artifacts::read_signed_bundle(runs_dir, &id) else {
            return Ok(false);
        };
        let path = runs_dir.join(run_id).join("bundle.json");
        if file_identity(&path).as_deref() != Some(identity) {
            return Ok(false);
        }
        self.project(&bundle, Some(identity), bundle.verdict.state, true)
    }

    /// A matching file stamp is useful only if the saved row can still
    /// be read. A damaged projection with a valid ID is reconstructed
    /// from the signed file. Unusable keys never become filesystem paths.
    fn cached_identities(
        &self,
        outcome: &mut ReconcileOutcome,
    ) -> Result<BTreeMap<String, Option<String>>, IndexError> {
        let mut stamps = BTreeMap::new();
        let Some(connection) = self.connection() else {
            return Ok(stamps);
        };
        let mut statement = connection.prepare(&format!("SELECT {COLUMNS} FROM runs"))?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            match row_to_run(row) {
                Ok(run) => {
                    stamps.insert(run.run_id, run.bundle_identity);
                }
                Err(_) => match row.get::<_, String>(0) {
                    Ok(id) if id.parse::<RunId>().is_ok() => {
                        stamps.insert(id, None);
                    }
                    _ => outcome.invalid_keys += 1,
                },
            }
        }
        Ok(stamps)
    }

    fn forget(&self, run_id: &str) -> Result<(), IndexError> {
        let Some(connection) = self.connection() else {
            return Ok(());
        };
        // `ON DELETE CASCADE` plus `foreign_keys = ON` takes the metric and
        // category rows with it.
        connection.execute("DELETE FROM runs WHERE run_id = ?1", [run_id])?;
        Ok(())
    }

    /// Applies a retention policy.
    ///
    /// `dry_run` selects and reports without touching anything, which is the
    /// mode this command should usually be run in first: deleting a benchmark
    /// result is not undoable, and the bundles are the only copy.
    pub(crate) fn prune(
        &self,
        runs_dir: &Path,
        policy: RetentionPolicy,
        dry_run: bool,
    ) -> Result<PruneOutcome, IndexError> {
        let mut outcome = PruneOutcome::default();
        if policy.is_empty() {
            return Ok(outcome);
        }

        let (all, unreadable) = self.list_rows(usize::MAX)?;
        if unreadable > 0 {
            // Refuse rather than delete from a view known to be incomplete.
            // The window is positional, so an invisible row moves it, and the
            // operation has no undo. Rebuilding the index is one restart away.
            return Err(IndexError::PartialView { unreadable });
        }
        let cutoff = policy
            .older_than_days
            .map(|days| {
                darcbench_protocol::Timestamp::now()
                    .checked_sub(std::time::Duration::from_secs(u64::from(days) * 86_400))
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "retention age is too large",
                        )
                    })
            })
            .transpose()?;

        // An mtime/size cache is never deletion authority. Verify every
        // position, including runs inside the keep window, before acting.
        let root = runs_dir
            .parent()
            .ok_or_else(|| std::io::Error::other("missing state directory"))?;
        let owner = darcbench_report::AgentKey::load(&root.join("agent.key"))
            .map_err(std::io::Error::other)?
            .public_key_b64();
        let mut checked = Vec::with_capacity(all.len());
        for run in all {
            let id = run.run_id.parse::<RunId>().map_err(std::io::Error::other)?;
            let (files, bundle) = crate::artifacts::RunFiles::inspect(runs_dir, &id)?;
            if bundle
                .signature
                .as_ref()
                .is_none_or(|signature| signature.public_key != owner)
                || bundle.run.finished_at != run.finished_at
                || bundle.verdict.state != run.result_state
                || bundle.digest().map_err(std::io::Error::other)? != run.bundle_digest
            {
                return Err(IndexError::PartialView { unreadable: 1 });
            }
            checked.push((run, files));
        }
        // Compare timestamps as instants, including mixed legacy precisions.
        checked.sort_by(|a, b| {
            b.0.finished_at
                .cmp(&a.0.finished_at)
                .then_with(|| a.0.run_id.cmp(&b.0.run_id))
        });
        for (position, (run, files)) in checked.into_iter().enumerate() {
            let too_old = cutoff.is_some_and(|cutoff| run.finished_at < cutoff);
            // `all` is newest first, so everything at or past `keep_last` is
            // outside the window.
            let beyond_window = policy.keep_last.is_some_and(|keep| position >= keep);
            if !(too_old || beyond_window) {
                continue;
            }
            if run.result_state == ResultState::Invalid {
                // DATA-MODEL.md: invalid results are retained. The reason a run
                // failed is often more informative than the run succeeding
                // would have been, and a retention policy that quietly deletes
                // the failures leaves a history that only ever went well.
                outcome.retained_as_evidence.push(run.run_id.clone());
                continue;
            }
            let bytes = files.bytes;
            if !dry_run {
                if let Err(error) = files.remove() {
                    outcome.failed.push((run.run_id.clone(), error.to_string()));
                    continue;
                }
                // The row goes only once the directory is actually gone, so a
                // failure leaves the run listed rather than invisible-but-present.
                if let Err(error) = self.forget(&run.run_id) {
                    outcome.failed.push((run.run_id.clone(), format!(
                        "Artifacts removed but the index update failed. Reconcile the index before pruning again. {error}"
                    )));
                }
            }
            outcome.bytes_freed += bytes;
            outcome.removed.push(run.run_id.clone());
        }
        Ok(outcome)
    }
}

/// What a [`RunIndex::reconcile`] pass changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ReconcileOutcome {
    pub(crate) indexed: Vec<String>,
    pub(crate) forgotten: Vec<String>,
    pub(crate) unreadable: Vec<String>,
    pub(crate) invalid_keys: usize,
}

impl ReconcileOutcome {
    pub(crate) fn is_noop(&self) -> bool {
        self.indexed.is_empty()
            && self.forgotten.is_empty()
            && self.unreadable.is_empty()
            && self.invalid_keys == 0
    }
}

#[derive(Clone, Debug)]
struct IndexedMetric {
    module: String,
    metric_key: String,
    value: f64,
    unit: String,
    direction: Direction,
}

#[derive(Clone, Debug)]
struct IndexedComparability {
    module: String,
    fingerprint: String,
    facts: BTreeMap<String, serde_json::Value>,
}

fn module_major_versions(modules: &[String]) -> BTreeMap<String, u64> {
    modules
        .iter()
        .filter_map(|module| {
            let (id, version) = module.rsplit_once('@')?;
            let major = version.split('.').next()?.parse().ok()?;
            Some((id.to_string(), major))
        })
        .collect()
}

fn fact_gaps(
    module: &str,
    before: &BTreeMap<String, serde_json::Value>,
    after: &BTreeMap<String, serde_json::Value>,
) -> (Vec<String>, Vec<String>) {
    let before = darcbench_report::comparison_fields(before.clone());
    let after = darcbench_report::comparison_fields(after.clone());
    let keys: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let mut changed = Vec::new();
    let mut missing = Vec::new();
    for key in keys {
        match (before.get(key), after.get(key)) {
            (Some(a), Some(b)) if a == b => {}
            (Some(_), Some(_)) => changed.push(key.clone()),
            // The first threshold crossing selected the batch in CPU 1.1
            // and memory 3.0. The next minor versions require confirmation.
            _ if key == "calibration_policy"
                && matches!(module, "cpu.mixed" | "memory.bandwidth") =>
            {
                changed.push(key.clone());
            }
            _ => missing.push(key.clone()),
        }
    }
    (changed, missing)
}
const COLUMNS: &str = "run_id, profile, result_state, finished_at, duration_ms, total_score, \
                       total_is_standard, scoring_model, agent_version, build_target, \
                       environment_digest, bundle_digest, modules, run_state, stopped_because, \
                       workload_profile, cycle_target_minutes, build_profile, uncalibrated, \
                       started_at, progress, bundle_identity";

fn row_to_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<IndexedRun> {
    let run_id: String = row.get(0)?;
    run_id.parse::<RunId>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let timestamp = |index: usize| {
        row.get::<_, String>(index)?
            .parse::<darcbench_protocol::Timestamp>()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
    };
    let modules: String = row.get(12)?;
    // Existing v7 caches may contain arithmetically correct totals from
    // interrupted runs. Apply the same rule when reading those rows.
    let run_state: String = row.get(13)?;
    let result_state = result_state_from_key(&row.get::<_, String>(2)?);
    let display_scores = run_state == "Completed" && result_state != ResultState::Invalid;
    Ok(IndexedRun {
        run_id,
        profile: row.get(1)?,
        workload_profile: row.get(15)?,
        cycle_target_minutes: row.get(16)?,
        build_profile: row.get(17)?,
        uncalibrated: row.get(18)?,
        run_state,
        stopped_because: row.get(14)?,
        result_state,
        started_at: timestamp(19)?,
        finished_at: timestamp(3)?,
        progress: row.get(20)?,
        duration_ms: row.get::<_, i64>(4)?.max(0) as u64,
        total_score: row.get::<_, Option<f64>>(5)?.filter(|_| display_scores),
        total_is_standard: display_scores && row.get(6)?,
        scoring_model: row.get(7)?,
        agent_version: row.get(8)?,
        agent_build_hash: None,
        build_target: row.get(9)?,
        environment_digest: row.get(10)?,
        bundle_digest: row.get(11)?,
        bundle_identity: row.get(21)?,
        modules: serde_json::from_str(&modules).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                12,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
    })
}

/// Coverage findings are independent. A known conflict cannot conceal an
/// unrecorded target or a second issue on the same side.
fn comparison_evidence_gaps(
    side: &str,
    counts: &darcbench_report::EvidenceCounts,
    problems: &mut Vec<String>,
    unknown: &mut Vec<String>,
) {
    for (count, explanation) in [
        (
            counts.unresolved_cache_latencies,
            "contains Valkey PING latencies reported as zero at the client timer resolution",
        ),
        (
            counts.unresolved_web_latencies,
            "contains a zero Web latency despite successful responses",
        ),
        (
            counts.undersampled_storage_tails,
            "has fewer than 100 operations per repetition for a QD1 p99 series",
        ),
        (
            counts.unresolved_storage_tails,
            "contains QD1 p99 observations below timer resolution",
        ),
        (
            counts.changed_comparability_modules,
            "changed workload settings between cycles",
        ),
        (
            counts.empty_web_capacity_windows,
            "contains Web capacity windows with no requests dispatched",
        ),
    ] {
        if count != 0 {
            problems.push(format!("The {side} {explanation}."));
        }
    }
    if counts.cpu_allocation_gaps != 0 {
        unknown.push(format!(
            "The {side} could not establish CPU quota, affinity or worker count."
        ));
    }
    if counts.system_inventory_gaps != 0 {
        unknown.push(format!(
            "The {side} has gaps in the system inventory needed by the measured modules."
        ));
    }
    if counts.unresolved_storage_targets != 0 {
        unknown.push(format!(
            "The {side} lacks a verified scratch device for storage.mixed."
        ));
    }
    // Network path gaps carry metric names in the per-module check.
    if !counts.all_contracts_checked() || counts.missing_comparability_records != 0 {
        unknown.push(format!(
            "The {side} lacks a complete, verified workload and comparison contract."
        ));
    }
}

/// Missing categories outside a plan are expected for local comparisons.
/// Other independent validation findings can rule out a comparison even
/// when fingerprints, module statuses and raw values line up perfectly.
fn comparison_validation_gaps(
    side: &str,
    profile: darcbench_protocol::Profile,
    reasons: &[darcbench_protocol::VerdictReason],
) -> Vec<String> {
    use darcbench_protocol::VerdictReason as Reason;
    reasons
        .iter()
        .filter_map(|reason| match reason {
            Reason::ExcessiveVariance { module } => {
                Some(format!("The {side} has a variance warning for {module}."))
            }
            Reason::MissingMetadata { field } => {
                Some(format!("The {side} lacks required metadata in {field}."))
            }
            Reason::RequiredModuleMissing { module } => profile
                .module_ids_v1()
                .contains(&module.as_str())
                .then(|| format!("The {side} lacks a required contribution from {module}.")),
            Reason::ModuleDegraded { module, .. } => Some(format!(
                "Independent validation found degraded measurements in {module} on the {side}."
            )),
            Reason::ErrorRateExceeded => Some(format!("The {side} exceeds the error rate limit.")),
            Reason::LoadGeneratorSaturated { module } => Some(format!(
                "The {side} has a load generation or response warning for {module}."
            )),
            // Covered by the verified state, lifecycle, build and profile checks.
            Reason::CustomProfile
            | Reason::ModuleFailed { .. }
            | Reason::IncompatibleBenchmarkVersion { .. }
            | Reason::SignatureInvalid
            | Reason::ScoreRecomputationMismatch
            | Reason::InsufficientDiskSpace
            | Reason::Interrupted
            | Reason::ClockAnomaly
            | Reason::ReplayDetected
            | Reason::EnvironmentChangedMidRun => None,
        })
        .collect()
}

/// Everything that makes two runs' numbers not directly comparable.
///
/// Reported rather than enforced. An operator comparing a run from before a
/// kernel upgrade with one from after is doing something legitimate and
/// interesting; what they must not do is read the difference as the machine
/// changing when it was the measurement that changed.
fn comparability_gaps(
    baseline: &IndexedRun,
    candidate: &IndexedRun,
    scope: ComparisonScope,
) -> Vec<String> {
    let mut gaps = Vec::new();
    if scope == ComparisonScope::SameHost
        && baseline.environment_digest != candidate.environment_digest
    {
        gaps.push(
            "These runs were taken on machines whose performance-relevant inventory differs \
             (CPU, memory, topology or storage stack). The difference below includes the \
             difference between the machines."
                .to_string(),
        );
    }
    if baseline.scoring_model != candidate.scoring_model {
        gaps.push(format!(
            "Scored by different models ({} and {}).",
            baseline.scoring_model, candidate.scoring_model
        ));
    }
    if baseline.profile != candidate.profile {
        gaps.push(format!(
            "Different profiles ({} and {}), so the two runs did not measure the same set of \
             work.",
            baseline.profile, candidate.profile
        ));
    }
    // Finding worth stating on the comparison rather than in a doc comment: the
    // metric rows come from cycle 0 and the totals beside them come from the
    // last complete cycle, so on a cycling run the two halves of the output
    // describe different moments. Reading flat metric rows under a large score
    // gap as "the totals are noise" is exactly the wrong conclusion.
    let workload = |run: &IndexedRun| {
        run.workload_profile
            .clone()
            .unwrap_or_else(|| run.profile.clone())
    };
    if workload(baseline) != workload(candidate) {
        gaps.push("The workload profiles use different sampling plans.".into());
    }
    if baseline.cycle_target_minutes != candidate.cycle_target_minutes {
        gaps.push("The target cycling durations differ.".into());
    }
    if baseline.cycle_target_minutes.is_some()
        || candidate.cycle_target_minutes.is_some()
        || workload(baseline) == "endurance"
        || workload(candidate) == "endurance"
    {
        gaps.push(
            "A cycling run reports opening-cycle metrics and last-complete-cycle scores. Check the sustained performance report for changes over time."
                .to_string(),
        );
    }
    if baseline.build_profile != "release" || candidate.build_profile != "release" {
        gaps.push("At least one result comes from a non-release build.".into());
    }
    if baseline.uncalibrated != candidate.uncalibrated {
        gaps.push("The scoring models differ in calibration status.".into());
    }
    if [baseline, candidate].iter().any(|run| {
        run.run_state != "Completed"
            || run.stopped_because.is_some()
            || run.result_state == ResultState::Invalid
    }) {
        gaps.push("At least one run was interrupted or invalid.".into());
    }
    if [baseline, candidate].iter().any(|run| {
        run.profile
            .parse::<darcbench_protocol::Profile>()
            .is_ok_and(|p| !p.is_standard())
            || run.result_state == ResultState::Custom
    }) {
        gaps.push("A custom profile has no standard comparison contract.".into());
    }
    if baseline.build_target != candidate.build_target {
        gaps.push(format!(
            "Different build targets ({} and {}).",
            baseline.build_target, candidate.build_target
        ));
    }
    if baseline.agent_version != candidate.agent_version {
        gaps.push(format!(
            "Different agent versions ({} and {}).",
            baseline.agent_version, candidate.agent_version
        ));
    }
    gaps
}

/// Catch a restored mtime after an in-place edit and a same-size replacement
/// by another inode. Coarse timestamps can still collide. This is only a cache
/// hint, never an authority for verification, comparison or removal.
fn file_identity(path: &Path) -> Option<String> {
    metadata_identity(&crate::config::regular_file_metadata(path).ok()?)
}

fn metadata_identity(meta: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    meta.is_file().then(|| {
        format!(
            "{CHECKED_IDENTITY}{}:{}:{}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec()
        )
    })
}

/// The direction the *reference profile* declares for a metric, falling back to
/// the bundle's own claim only where there is no anchor.
///
/// The same rule the scoring model follows, and for the same reason: the
/// reference profile is this build's own data, and the bundle is written by the
/// machine under test. Trusting `metric.direction` here would have undone one
/// commit later exactly what removing it from `normalise` achieved - a bundle
/// relabelling `latency_fsync.mean` as higher-is-better would score 0.01x
/// correctly while `compare` rendered the same degradation as `+300%`, in the
/// one table an operator reads to decide whether something regressed.
///
/// The fallback is not a hole. A metric with no anchor contributes to no score
/// either (it is listed in `unreferenced_metrics`), so all that is at stake is
/// how its comparison row is oriented, and the bundle's claim is the only
/// statement about it that exists.
fn anchor_direction(
    model: &darcbench_scoring::ScoringModel,
    module_id: &str,
    metric_key: &str,
    declared: Direction,
) -> Direction {
    model
        .reference
        .get(module_id, metric_key)
        .map(|anchor| anchor.direction)
        .unwrap_or(declared)
}

fn direction_key(direction: Direction) -> &'static str {
    match direction {
        Direction::HigherIsBetter => "higher_is_better",
        Direction::LowerIsBetter => "lower_is_better",
    }
}

/// Stored as the protocol's own wire name, via the protocol's own serialiser.
///
/// A hand-written match here would be a second copy of the state list that
/// compiles until somebody adds a variant, and then classifies it by hand -
/// which is how an index quietly disagrees with the bundles it indexes.
fn result_state_key(state: ResultState) -> String {
    serde_json::to_value(state)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "invalid".into())
}

fn result_state_from_key(key: &str) -> ResultState {
    // Unknown states read as `Invalid` rather than as the most generous option.
    // A row this build does not understand has not been validated by anything
    // it can check.
    serde_json::from_value(serde_json::Value::String(key.to_string()))
        .unwrap_or(ResultState::Invalid)
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use darcbench_protocol::metrics::{Metric, ModuleResult, ModuleStatus};
    use darcbench_protocol::stats::Summary;
    use darcbench_protocol::{ModuleId, ModuleRef, Profile, RunState, Verdict};
    use darcbench_report::bundle::{
        attach_comparability_records, BundleMeta, RunRecord, TelemetrySummary,
    };
    use darcbench_report::AgentKey;

    fn bundle(total: Option<f64>, state: ResultState, metrics: Vec<Metric>) -> Bundle {
        let now = darcbench_protocol::Timestamp::now();
        let module = ModuleRef {
            id: ModuleId::new("cpu.mixed").unwrap(),
            version: "1.0.0".into(),
        };
        let mut meta = BundleMeta::new("0.1.0-test");
        meta.build_profile = "release".into();
        let mut scores = darcbench_scoring::ScoringModel::current().score_run(Profile::Quick, &[]);
        scores.total = total;
        Bundle {
            meta,
            run: RunRecord {
                workload_profile: None,
                cycle_target_minutes: None,
                run_id: RunId::try_new().unwrap(),
                profile: Profile::Quick,
                state: RunState::Completed,
                started_at: now,
                finished_at: now,
                duration_ms: 1234,
                modules: vec![module.clone()],
                environment_digest: "sha256:machine".into(),
                events_digest: "sha256:events".into(),
                event_count: 5,
                stopped_because: None,
                guards_not_enforced: vec![],
                comparability_not_recorded: vec![],
            },
            environment: darcbench_inventory::Inventory::collect(),
            modules: vec![ModuleResult {
                module,
                status: ModuleStatus::Completed,
                cycle: 0,
                started_at: now,
                finished_at: now,
                duration_ms: 1234.0,
                metrics,
                warnings: vec![],
                error: None,
                context: Default::default(),
            }],
            scores,
            verdict: Verdict {
                state,
                reasons: vec![],
                validator_version: "dbv/0.1.0".into(),
            },
            telemetry: TelemetrySummary::default(),
            sustained_diagnosis: None,
            signature: None,
        }
    }

    fn metric(key: &str, value: f64, direction: Direction) -> Metric {
        Metric {
            key: key.into(),
            label: key.into(),
            value,
            unit: "ops/s".into(),
            direction,
            summary: Summary {
                n: 5,
                ..Default::default()
            },
            samples: vec![],
            outliers: vec![],
            measures_dispersion: false,
            tail_quantile: false,
        }
    }

    fn fingerprint(bundle: &mut Bundle) {
        fingerprint_with(bundle, &[]);
    }

    fn fingerprint_with(bundle: &mut Bundle, keys: &[&str]) {
        let environment = serde_json::to_value(&bundle.environment).unwrap();
        let declared = keys
            .iter()
            .map(|key| (*key).to_string())
            .collect::<Vec<_>>();
        let missing =
            attach_comparability_records(&mut bundle.modules, &bundle.meta, &environment, &|_| {
                declared.clone()
            });
        assert!(
            missing.is_empty(),
            "missing comparability facts: {missing:?}"
        );
        bundle
            .sign(&AgentKey::generate().expect("key generation"))
            .expect("bundle signing");
    }

    #[test]
    fn history_paging_preserves_exact_order_after_insert_and_prune() {
        let index = RunIndex::in_memory().unwrap();
        let mut b = bundle(None, ResultState::Partial, Vec::new());
        let key = |n: usize| format!("run_{n:032x}");
        for n in (1..=205).rev() {
            b.run.run_id = key(n).parse().unwrap();
            b.run.finished_at = match n {
                1 => "2026-01-02T00:00:00.123000001Z",
                2 => "2026-01-02T00:00:00.123001Z",
                3 => "2026-01-02T00:00:00.123Z",
                _ => "2026-01-02T00:00:00Z",
            }
            .parse()
            .unwrap();
            index.record(&b, None).unwrap();
        }
        let expected: Vec<_> = index
            .list(300)
            .unwrap()
            .into_iter()
            .map(|r| r.run_id)
            .collect();
        assert_eq!(expected.len(), 205);
        assert_eq!(expected[0..4], [key(2), key(1), key(3), key(4)]);
        let first = index.history_page(None, 200).unwrap();
        let cursor = first.next.unwrap();
        assert_eq!(
            cursor.encode(),
            format!("2026-01-02T00:00:00Z~{}", key(200))
        );
        assert_eq!(first.skipped, 0);
        assert_eq!(first.runs.len(), 200);
        for width in [1, 2, 5, 49, 200] {
            let mut seen = Vec::new();
            let mut after = None;
            loop {
                let page = index.history_page(after.as_ref(), width).unwrap();
                assert!(page.runs.len() <= width);
                seen.extend(page.runs.into_iter().map(|r| r.run_id));
                assert!(seen.len() <= expected.len());
                let Some(next) = page.next else { break };
                assert!(!seen.is_empty());
                after = HistoryCursor::parse(&next.encode());
                assert_eq!(after.as_ref(), Some(&next));
            }
            assert_eq!(seen, expected);
        }
        index
            .connection()
            .unwrap()
            .execute("DELETE FROM runs WHERE run_id = ?1", [key(200)])
            .unwrap();
        b.run.run_id = key(206).parse().unwrap();
        b.run.finished_at = "2026-01-02T00:00:02Z".parse().unwrap();
        index.record(&b, None).unwrap();
        let rest = index.history_page(Some(&cursor), 5).unwrap();
        assert_eq!(
            rest.runs.into_iter().map(|r| r.run_id).collect::<Vec<_>>(),
            expected[200..]
        );
        assert!(rest.next.is_none());
    }

    #[test]
    fn saved_pages_report_skipped_rows_and_refuse_an_unusable_sort_key() {
        let index = RunIndex::in_memory().unwrap();
        let mut b = bundle(None, ResultState::Partial, Vec::new());
        for n in [1, 2] {
            b.run.run_id = format!("run_{n:032x}").parse().unwrap();
            index.record(&b, None).unwrap();
        }
        index
            .connection()
            .unwrap()
            .execute(
                "UPDATE runs SET started_at='not a timestamp' WHERE run_id < ?1",
                [b.run.run_id.as_str()],
            )
            .unwrap();
        let page = index.history_page(None, 1).unwrap();
        assert_eq!(page.skipped, 1);
        assert!(page.runs.is_empty());
        let cursor = page.next.unwrap();
        assert_eq!(
            index.history_page(Some(&cursor), 1).unwrap().runs[0].run_id,
            b.run.run_id.as_str()
        );
        index
            .connection()
            .unwrap()
            .execute(
                "UPDATE runs SET finished_at='untrusted text' WHERE run_id < ?1",
                [b.run.run_id.as_str()],
            )
            .unwrap();
        assert!(index.history_page(None, 1).is_err());
        assert!(RunIndex::unavailable().history_page(None, 5).is_err());
        for n in [0, 201, usize::MAX] {
            assert!(index.history_page(None, n).is_err());
        }
        let valid = cursor.encode();
        for s in [
            "".to_owned(),
            format!("{valid} "),
            valid.replace('~', "/"),
            valid.replace("run_", "RUN_"),
            valid.replace('Z', "+00:00"),
            "a".repeat(81),
        ] {
            assert!(HistoryCursor::parse(&s).is_none());
        }
    }

    #[test]
    fn list_and_retention_share_the_tie_break_for_simultaneous_finishes() {
        let index = RunIndex::in_memory().unwrap();
        let mut b = bundle(None, ResultState::Partial, Vec::new());
        for n in [3, 2, 1] {
            b.run.run_id = format!("run_{n:032x}").parse().unwrap();
            index.record(&b, None).unwrap();
        }
        assert_eq!(index.list(1).unwrap()[0].run_id, b.run.run_id.as_str());
    }

    #[test]
    fn a_recorded_bundle_comes_back_without_opening_the_file() {
        let index = RunIndex::in_memory().unwrap();
        let bundle = bundle(
            Some(742.0),
            ResultState::Partial,
            vec![metric("single", 100.0, Direction::HigherIsBetter)],
        );
        index.record(&bundle, None).unwrap();

        let listed = index.list(10).unwrap();
        assert_eq!(listed.len(), 1);
        let run = &listed[0];
        assert_eq!(run.run_id, bundle.run.run_id.as_str());
        assert_eq!(run.total_score, Some(742.0));
        assert_eq!(run.result_state, ResultState::Partial);
        assert_eq!(run.modules, vec!["cpu.mixed@1.0.0".to_string()]);
        assert_eq!(index.get(run.run_id.as_str()).unwrap().as_ref(), Some(run));
    }

    #[test]
    fn cached_history_neither_creates_nor_migrates_and_observes_committed_rows() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&root).unwrap();
        let path = root.join(INDEX_FILE);
        let cached = |limit| RunIndex::cached_runs(path.clone(), limit);
        assert!(cached(10).unwrap().is_empty());
        assert!(!path.exists());
        crate::artifacts::write_new(&path, b"").unwrap();
        assert!(cached(10).unwrap().is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        let index = RunIndex::open(path.clone()).unwrap();
        let b = bundle(None, ResultState::Partial, Vec::new());
        index.record(&b, None).unwrap();
        assert_eq!(cached(10).unwrap(), index.list(10).unwrap());
        assert_eq!(cached(1).unwrap()[0].run_id, b.run.run_id.as_str());
        assert!(cached(0).unwrap().is_empty());
        let db = index.connection().unwrap();
        db.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
            .unwrap();
        assert!(cached(1).unwrap().is_empty());
        assert_eq!(
            RunIndex::inspect_schema(&db, &path, false).unwrap(),
            SCHEMA_VERSION - 1
        );
        db.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(matches!(cached(1), Err(IndexError::FutureSchema { .. })));
        drop(db);
        drop(index);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Re-recording a run must replace it, not accumulate it. A rescore under a
    /// new model writes a new bundle for a run that already exists.
    #[test]
    fn recording_the_same_run_twice_replaces_rather_than_duplicates() {
        let index = RunIndex::in_memory().unwrap();
        let mut bundle = bundle(
            Some(100.0),
            ResultState::Local,
            vec![
                metric("a", 1.0, Direction::HigherIsBetter),
                metric("b", 2.0, Direction::HigherIsBetter),
            ],
        );
        index.record(&bundle, None).unwrap();

        bundle.scores.total = Some(200.0);
        bundle.modules[0].metrics.pop();
        index.record(&bundle, None).unwrap();

        assert_eq!(index.count().unwrap(), 1);
        assert_eq!(index.list(10).unwrap()[0].total_score, Some(200.0));
        assert_eq!(
            index.metrics_of(bundle.run.run_id.as_str()).unwrap().len(),
            1,
            "a metric the new bundle no longer carries must not survive in the index"
        );
    }

    fn compare_pair(mut a: Bundle, mut b: Bundle) -> Comparison {
        let index = RunIndex::in_memory().unwrap();
        b.run.run_id = RunId::try_new().unwrap();
        for run in [&mut a, &mut b] {
            fingerprint(run);
            index.record(run, None).unwrap();
        }
        index
            .compare(a.run.run_id.as_str(), b.run.run_id.as_str())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn invalid_totals_are_hidden_on_insert_and_when_reading_existing_history() {
        let mut b = bundle(Some(123.0), ResultState::Partial, vec![]);
        b.scores.total_is_standard = true;
        for (lifecycle, recorded, checked, shown) in [
            (
                RunState::Completed,
                ResultState::Partial,
                ResultState::Partial,
                true,
            ),
            (
                RunState::Cancelled,
                ResultState::Partial,
                ResultState::Partial,
                false,
            ),
            (
                RunState::Failed,
                ResultState::Invalid,
                ResultState::Invalid,
                false,
            ),
            (
                RunState::Completed,
                ResultState::Invalid,
                ResultState::Partial,
                false,
            ),
            (
                RunState::Completed,
                ResultState::Partial,
                ResultState::Invalid,
                false,
            ),
        ] {
            let index = RunIndex::in_memory().unwrap();
            b.verdict.state = recorded;
            b.run.state = lifecycle;
            index
                .project(&b, None, checked, b.verify_signature().is_ok())
                .unwrap();
            let row = index.get(b.run.run_id.as_str()).unwrap().unwrap();
            assert_eq!(row.total_score, shown.then_some(123.0));
            assert_eq!(row.total_is_standard, shown);
            if checked == recorded {
                index
                    .connection()
                    .unwrap()
                    .execute("UPDATE runs SET total_score=456, total_is_standard=1", [])
                    .unwrap();
                let cached = index.list(1).unwrap().remove(0);
                assert_eq!(cached.total_score, shown.then_some(456.0));
                assert_eq!(cached.total_is_standard, shown);
            }
        }
    }

    #[test]
    fn history_preserves_start_time_and_progress_in_the_last_pass() {
        let index = RunIndex::in_memory().unwrap();
        let mut b = bundle(None, ResultState::Invalid, vec![]);
        b.run.started_at = "2026-01-01T00:00:00.010Z".parse().unwrap();
        b.run.finished_at = "2026-01-01T00:02:00.000Z".parse().unwrap();
        b.run.state = RunState::Cancelled;
        b.run.modules.push(ModuleRef {
            id: ModuleId::new("memory.bandwidth").unwrap(),
            version: "3.0.0".into(),
        });
        let mut measured = b.modules[0].clone();
        measured.cycle = 1;
        measured.status = ModuleStatus::Degraded;
        let mut interrupted = measured.clone();
        interrupted.module = b.run.modules[1].clone();
        interrupted.status = ModuleStatus::Cancelled;
        b.modules.extend([measured, interrupted]);
        index.record(&b, None).unwrap();
        let row = index.get(b.run.run_id.as_str()).unwrap().unwrap();
        assert_eq!(row.started_at, b.run.started_at);
        assert_eq!(row.finished_at, b.run.finished_at);
        assert_eq!(row.progress, 0.5);
        assert_eq!(row.run_state, "Cancelled");
        assert_eq!(crate::runner::cycle_progress(&b.modules, 2, 2), 0.0);
    }

    #[test]
    fn signed_fingerprints_cannot_turn_missing_or_mismatched_metrics_green() {
        let mut a = bundle(None, ResultState::Partial, vec![]);
        let empty = compare_pair(a.clone(), a.clone());
        assert_eq!(empty.comparability_status, ComparabilityStatus::Unknown);
        a.modules[0]
            .metrics
            .push(metric("one", 4.0, Direction::HigherIsBetter));
        let mut b = a.clone();
        b.modules[0].metrics[0].key = "another".into();
        let different = compare_pair(a.clone(), b);
        assert_eq!(
            different.comparability_status,
            ComparabilityStatus::Incomparable
        );
        assert_eq!(different.unmatched.len(), 2);
        for change_unit in [true, false] {
            let mut b = a.clone();
            let m = &mut b.modules[0].metrics[0];
            if change_unit {
                m.unit = "bytes".into();
            } else {
                m.direction = Direction::LowerIsBetter;
            }
            let result = compare_pair(a.clone(), b);
            assert!(result.metrics.is_empty());
            assert_eq!(
                result.comparability_status,
                ComparabilityStatus::Incomparable
            );
        }
    }

    #[test]
    fn comparisons_retain_profile_and_lifecycle_evidence() {
        let a = bundle(
            None,
            ResultState::Partial,
            vec![metric("one", 4.0, Direction::HigherIsBetter)],
        );
        for change in 0..6 {
            let mut b = a.clone();
            match change {
                0 => b.meta.build_profile = "debug".into(),
                1 => b.run.state = RunState::Failed,
                2 => b.verdict.state = ResultState::Invalid,
                3 => b.run.workload_profile = Some(Profile::Deep),
                4 => b.run.cycle_target_minutes = Some(2),
                _ => b.run.profile = Profile::Custom,
            }
            let result = compare_pair(a.clone(), b);
            assert_eq!(
                result.comparability_status,
                ComparabilityStatus::Incomparable
            );
            assert_eq!(result.metrics.len(), 1);
        }
    }

    #[test]
    fn signed_network_comparisons_use_measured_families_instead_of_dns_availability() {
        let mut b: Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        // A frozen synthetic module from the v3 offline transport double.
        // No public measurement or original signature enters this comparison.
        b.modules = vec![serde_json::from_str(include_str!(
            "../../darcbench-report/tests/fixtures/network-v3-module.json"
        ))
        .unwrap()];
        b.run.profile = Profile::Custom;
        b.run.workload_profile = Some(Profile::Quick);
        b.run.modules = vec![b.modules[0].module.clone()];
        b.run.environment_digest = b.environment.performance_digest();
        b.scores = darcbench_scoring::ScoringModel::current().score_run(b.run.profile, &b.modules);
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        let runs = root.join("runs");
        crate::config::prepare_state_dir(&root).unwrap();
        crate::config::create_private_directory(&runs).unwrap();
        let save = |b: &mut Bundle| {
            let id = RunId::try_new().unwrap();
            b.run.run_id = id.clone();
            b.modules[0]
                .context
                .remove(darcbench_report::bundle::COMPARABILITY_CONTEXT_KEY);
            fingerprint_with(
                b,
                &[
                    "module.version",
                    "agent.build_target",
                    "endpoints",
                    "ipv6_available",
                ],
            );
            let outcome = darcbench_report::verify_offline(b);
            assert!(outcome.evidence.is_ok(), "{outcome:?}");
            assert_eq!(outcome.signature_valid, Some(true));
            assert_eq!(outcome.recomputation_matched, Some(true));
            let dir = runs.join(id.as_str());
            crate::config::create_private_directory(&dir).unwrap();
            crate::artifacts::write_new(&dir.join("bundle.json"), &serde_json::to_vec(&b).unwrap())
                .unwrap();
            id
        };
        b.meta.agent_build_hash = Some(format!("sha256:{}", "a".repeat(64)));
        let baseline = save(&mut b);
        let mut other = b.clone();
        other.meta.agent_build_hash = Some(format!("sha256:{}", "b".repeat(64)));
        let different = save(&mut other);
        other.meta.agent_build_hash = None;
        let legacy = save(&mut other);
        other.meta.agent_build_hash = Some("sha256:invalid\nprivate data".into());
        let malformed = save(&mut other);
        for scope in [ComparisonScope::SameHost, ComparisonScope::CrossHost] {
            let pair = |id| {
                RunIndex::compare_saved_with_scope(&runs, &baseline, id, scope)
                    .unwrap()
                    .unwrap()
            };
            let changed = pair(&different);
            assert!(changed
                .incomparable_reasons
                .iter()
                .any(|r| r.contains("executable hashes differ")));
            assert_eq!(
                changed.baseline.comparison_summary()["agent_build_hash"],
                format!("sha256:{}", "a".repeat(64))
            );
            assert_eq!(
                changed.candidate.comparison_summary()["agent_build_hash"],
                format!("sha256:{}", "b".repeat(64))
            );
            for id in [&legacy, &malformed] {
                let unknown = pair(id);
                assert!(unknown
                    .comparability_unknown_reasons
                    .iter()
                    .any(|r| r.contains("executable hash")));
                assert!(unknown.candidate.comparison_summary()["agent_build_hash"].is_null());
                assert!(!unknown.comparable);
            }
        }
        let mut measured = b.modules[0].context["download_attempts"]["download.single"].clone();
        measured[0]["streams"][0]["ipv6"] = true.into();
        let compare = |b: &mut Bundle, attempts: &serde_json::Value| {
            b.modules[0].context.get_mut("download_attempts").unwrap()["download.single"] =
                attempts.clone();
            let candidate = save(b);
            RunIndex::compare_saved(&runs, &baseline, &candidate)
                .unwrap()
                .unwrap()
        };
        let warmup = compare(&mut b, &measured);
        let mut unreadable = b.clone();
        unreadable.environment.gaps.push(darcbench_inventory::Gap {
            field: "platform.cgroup_cpu_limit".into(),
            reason: "quota unavailable".into(),
        });
        let unknown_budget = compare(&mut unreadable, &measured);
        assert!(unknown_budget
            .comparability_unknown_reasons
            .iter()
            .any(|r| { r.contains("candidate") && r.contains("CPU quota") }));
        assert!(!unknown_budget.comparable);
        assert_eq!(unknown_budget.metrics, warmup.metrics);
        measured[1]["streams"][0]["ipv6"] = true.into();
        let mixed = compare(&mut b, &measured);
        for record in measured.as_array_mut().unwrap() {
            record["streams"][0]["ipv6"] = true.into();
        }
        let changed = compare(&mut b, &measured);
        std::fs::remove_dir_all(root).unwrap();
        let mentions_family = |s: &String| s.contains("download.single") && s.contains("IP famil");
        assert!(!warmup.incomparable_reasons.iter().any(mentions_family));
        assert!(!warmup
            .comparability_unknown_reasons
            .iter()
            .any(mentions_family));
        assert!(mixed
            .comparability_unknown_reasons
            .iter()
            .any(mentions_family));
        assert!(changed.incomparable_reasons.iter().any(mentions_family));
        assert_eq!(changed.metrics, warmup.metrics);
    }

    #[test]
    fn comparisons_bind_legacy_runtime_flags_without_replacing_the_signed_record() {
        let index = RunIndex::in_memory().unwrap();
        let mut template = bundle(
            None,
            ResultState::Partial,
            vec![metric(
                "crypto_sha256.multi",
                42.0,
                Direction::HigherIsBetter,
            )],
        );
        template.environment.platform.architecture = "x86_64".into();
        template.meta.build_target = "x86_64-linux".into();
        let baselines = ["1.2.1", "2.0.0", "3.0.0", "4.0.0"];
        let record = |version: &str, ssse3: Option<bool>| {
            let mut b = template.clone();
            b.run.run_id = RunId::try_new().unwrap();
            b.run.modules[0].version = version.into();
            b.modules[0].module.version = version.into();
            let ctx = &mut b.modules[0].context;
            ctx.insert("threads".into(), 2.into());
            ctx.insert("calibration_policy".into(), "confirm_threshold_v1".into());
            if let Some(ssse3) = ssse3 {
                ctx.insert(
                    "isa_dispatch".into(),
                    serde_json::json!({
                        "sha": true, "sse2": true, "ssse3": ssse3, "sse4.1": true,
                        "aes": true, "avx2": true, "avx512f": false, "vaes": false,
                        "pclmulqdq": true, "bmi2": true, "sha256_acceleration_eligible": ssse3
                    }),
                );
            }
            let mut keys = vec![
                "module.version",
                "platform.architecture",
                "agent.build_target",
                "threads",
                "calibration_policy",
            ];
            if baselines.contains(&version) {
                keys.push("isa_dispatch");
            }
            fingerprint_with(&mut b, &keys);
            index.record(&b, None).unwrap();
            b.verify_signature().unwrap();
            let original = darcbench_report::bundle::verified_comparability_record(&b.modules[0])
                .unwrap()
                .unwrap();
            assert_eq!(
                original.facts.contains_key("isa_dispatch"),
                baselines.contains(&version)
            );
            b.run.run_id
        };
        let baseline = record("1.2.0", Some(true));
        let compare = |left: &RunId, right: &RunId| {
            index
                .compare(left.as_str(), right.as_str())
                .unwrap()
                .unwrap()
        };
        let runs = baselines.map(|version| record(version, Some(true)));
        assert!(compare(&baseline, &runs[0]).comparable);
        // Keep every CPU major separate even on the same machine with
        // identical flags and measurement settings.
        for (i, run) in runs.iter().enumerate() {
            assert!(compare(run, &record(baselines[i], Some(true))).comparable);
            for (j, previous) in runs[..i].iter().enumerate() {
                let cross = compare(run, previous);
                assert_eq!(
                    cross.comparability_status,
                    ComparabilityStatus::Incomparable,
                    "{} vs {}",
                    baselines[i],
                    baselines[j]
                );
                assert!(cross
                    .incomparable_reasons
                    .iter()
                    .any(|s| s.contains("major versions")));
            }
        }
        for version in ["1.2.0", "1.2.1"] {
            let changed = compare(&baseline, &record(version, Some(false)));
            assert_eq!(
                changed.comparability_status,
                ComparabilityStatus::Incomparable
            );
            assert!(changed
                .incomparable_reasons
                .iter()
                .any(|s| s.contains("isa_dispatch")));
        }
        assert_eq!(
            compare(&baseline, &record("1.2.0", None)).comparability_status,
            ComparabilityStatus::Unknown
        );
    }

    #[test]
    fn a_structural_omission_is_profile_specific_and_does_not_mask_other_reasons() {
        use darcbench_protocol::VerdictReason as Reason;
        let mut reasons = vec![Reason::RequiredModuleMissing {
            module: ModuleId::new("network.transfer").unwrap(),
        }];
        assert!(comparison_validation_gaps("baseline", Profile::Quick, &reasons).is_empty());
        assert_eq!(
            comparison_validation_gaps("baseline", Profile::Standard, &reasons).len(),
            1
        );
        reasons.push(Reason::ExcessiveVariance {
            module: ModuleId::new("cpu.mixed").unwrap(),
        });
        reasons.push(Reason::MissingMetadata {
            field: "run.events_digest".into(),
        });
        let gaps = comparison_validation_gaps("candidate", Profile::Quick, &reasons);
        assert_eq!(gaps.len(), 2);
        assert!(gaps[0].contains("cpu.mixed"));
        assert!(gaps[1].contains("run.events_digest"));
    }

    #[test]
    fn saved_quick_pairs_keep_structural_omissions_separate_from_validation_failures() {
        // Preserve the original signed bytes. Serializing a historical
        // inventory for display redacts its legacy mount details.
        let stable =
            include_bytes!("../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json");
        let unstable =
            include_bytes!("../../../corpus/2026-08/run_80a1e5d06694a48bf4f64fa406993fd6.json");
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        let runs = root.join("runs");
        crate::config::prepare_state_dir(&root).unwrap();
        crate::config::create_private_directory(&runs).unwrap();
        let compare = |raw: &[u8]| {
            let bundle: Bundle = serde_json::from_slice(raw).unwrap();
            let checked = darcbench_report::verify_offline(&bundle);
            assert_eq!(checked.verdict.state, ResultState::Partial);
            assert_eq!(checked.signature_valid, Some(true));
            assert_eq!(checked.recomputation_matched, Some(true));
            assert!(bundle
                .modules
                .iter()
                .all(|m| m.status == ModuleStatus::Completed));
            let id = &bundle.run.run_id;
            let dir = runs.join(id.as_str());
            crate::config::create_private_directory(&dir).unwrap();
            crate::artifacts::write_new(&dir.join("bundle.json"), raw).unwrap();
            RunIndex::compare_saved(&runs, id, id).unwrap().unwrap()
        };
        let clean = compare(stable);
        let variance = compare(unstable);
        let mut missing: Bundle = serde_json::from_slice(stable).unwrap();
        missing.run.run_id = RunId::try_new().unwrap();
        missing.run.events_digest.clear();
        missing.verdict.reasons.clear();
        missing.verdict.state = ResultState::SelfReported;
        missing.sign(&AgentKey::generate().unwrap()).unwrap();
        let metadata = compare(&serde_json::to_vec(&missing).unwrap());
        std::fs::remove_dir_all(root).unwrap();

        // Historical workloads have no checked fingerprint. Required
        // categories outside Quick alone must not add a conflict.
        assert_eq!(clean.comparability_status, ComparabilityStatus::Unknown);
        assert!(
            clean.incomparable_reasons.is_empty(),
            "{:?}",
            clean.incomparable_reasons
        );
        for (view, reason) in [(&variance, "variance"), (&metadata, "run.events_digest")] {
            assert!(!view.comparable);
            assert_eq!(view.comparability_status, ComparabilityStatus::Incomparable);
            for side in ["baseline", "candidate"] {
                assert!(view
                    .incomparable_reasons
                    .iter()
                    .any(|s| s.contains(side) && s.contains(reason)));
            }
            assert!(!view.metrics.is_empty());
        }
    }

    #[test]
    fn a_signed_claim_cannot_promote_a_read_only_comparison() {
        let mut b: Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .unwrap();
        // Reuse the historical observations. Change the experiment, sign
        // it ourselves and deliberately claim a more permissive verdict.
        b.run.run_id = RunId::try_new().unwrap();
        b.run.profile = Profile::ReadOnly;
        b.modules.retain(|m| {
            Profile::ReadOnly
                .module_ids_v1()
                .contains(&m.module.id.as_str())
        });
        b.run.modules = b.modules.iter().map(|m| m.module.clone()).collect();
        b.run.environment_digest = b.environment.performance_digest();
        b.scores = darcbench_scoring::ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.verdict.state = ResultState::SelfReported;
        b.sign(&AgentKey::generate().unwrap()).unwrap();
        let outcome = darcbench_report::verify_offline(&b);
        assert_eq!(outcome.verdict.state, ResultState::Custom, "{outcome:?}");
        assert_eq!(outcome.signature_valid, Some(true));
        assert_eq!(outcome.recomputation_matched, Some(true));

        let id = &b.run.run_id;
        let root = std::env::temp_dir().join(id.as_str());
        let runs = root.join("runs");
        crate::config::prepare_state_dir(&root).unwrap();
        crate::config::create_private_directory(&runs).unwrap();
        let dir = runs.join(id.as_str());
        crate::config::create_private_directory(&dir).unwrap();
        crate::artifacts::write_new(&dir.join("bundle.json"), &serde_json::to_vec(&b).unwrap())
            .unwrap();
        let view = RunIndex::compare_saved(&runs, id, id).unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(view.baseline.result_state, ResultState::Custom);
        assert_eq!(view.candidate.result_state, ResultState::Custom);
        assert_eq!(view.baseline.bundle_digest, b.digest().unwrap());
        assert!(view
            .incomparable_reasons
            .iter()
            .any(|r| r.contains("custom profile")));
        assert!(!view.comparable);
    }

    #[test]
    fn comparison_uses_signed_files_even_if_a_replacement_has_the_same_size() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        let runs = root.join("runs");
        crate::config::prepare_state_dir(&root).unwrap();
        crate::config::create_private_directory(&runs).unwrap();
        let mut a = bundle(
            None,
            ResultState::Partial,
            vec![metric("one", 4.0, Direction::HigherIsBetter)],
        );
        fingerprint(&mut a);
        let id = &a.run.run_id;
        let dir = runs.join(id.as_str());
        crate::config::create_private_directory(&dir).unwrap();
        let file = dir.join("bundle.json");
        let raw = serde_json::to_vec(&a).unwrap();
        crate::artifacts::write_new(&file, &raw).unwrap();
        assert!(RunIndex::compare_saved(&runs, id, id).unwrap().is_some());
        a.modules[0].metrics[0].value = 5.0;
        let modified = serde_json::to_vec(&a).unwrap();
        assert_eq!(modified.len(), raw.len());
        std::fs::write(&file, modified).unwrap();
        assert!(RunIndex::compare_saved(&runs, id, id).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The comparison's one non-obvious rule: a doubled latency is a
    /// regression, however the arithmetic falls out.
    #[test]
    fn comparison_ratios_are_direction_adjusted() {
        let index = RunIndex::in_memory().unwrap();
        let mut baseline = bundle(
            Some(500.0),
            ResultState::Local,
            vec![
                metric("throughput", 100.0, Direction::HigherIsBetter),
                metric("latency", 1.0, Direction::LowerIsBetter),
            ],
        );
        let mut candidate = bundle(
            Some(600.0),
            ResultState::Local,
            vec![
                metric("throughput", 200.0, Direction::HigherIsBetter),
                metric("latency", 2.0, Direction::LowerIsBetter),
            ],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        fingerprint(&mut baseline);
        fingerprint(&mut candidate);
        index.record(&baseline, None).unwrap();
        index.record(&candidate, None).unwrap();

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .expect("both runs are indexed");

        let by_key: BTreeMap<_, _> = comparison
            .metrics
            .iter()
            .map(|d| (d.metric_key.as_str(), d.ratio))
            .collect();
        assert_eq!(
            by_key["throughput"], 2.0,
            "doubled throughput is twice as good"
        );
        assert_eq!(
            by_key["latency"], 0.5,
            "doubled latency is half as good, not twice as good"
        );
        assert!(
            comparison.comparable,
            "{:?}",
            comparison.incomparable_reasons
        );
    }

    #[test]
    fn historical_runs_without_fingerprints_have_unknown_comparability() {
        let index = RunIndex::in_memory().unwrap();
        let baseline = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        let mut candidate = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        for bundle in [&baseline, &candidate] {
            index.record(bundle, None).unwrap();
        }

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(
            comparison.comparability_status,
            ComparabilityStatus::Unknown
        );
        assert!(!comparison.comparable);
        assert_eq!(comparison.comparability_unknown_reasons.len(), 1);
        assert!(comparison.incomparable_reasons.is_empty());
    }

    #[test]
    fn different_workload_major_versions_are_incomparable_without_fingerprints() {
        let index = RunIndex::in_memory().unwrap();
        let baseline = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        let mut candidate = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        candidate.run.modules[0].version = "2.0.0".into();
        candidate.modules[0].module.version = "2.0.0".into();
        for bundle in [&baseline, &candidate] {
            index.record(bundle, None).unwrap();
        }

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(
            comparison.comparability_status,
            ComparabilityStatus::Incomparable
        );
        assert!(!comparison.comparable);
        assert!(comparison.incomparable_reasons[0].contains("major versions"));
    }

    #[test]
    fn loopback_latency_only_compares_at_the_same_relative_load() {
        use serde_json::json;
        let index = RunIndex::in_memory().unwrap();
        let registry = darcbench_modules::Registry::builtin();
        let id = ModuleId::new("web.static").unwrap();
        let module = registry.get(&id).unwrap();
        let manifest = module.manifest();
        let keys: Vec<_> = manifest.comparability.iter().map(String::as_str).collect();
        let build = |share: f64, capacity: f64| {
            let mut b = bundle(
                Some(500.0),
                ResultState::Local,
                vec![metric("latency.small_p99", 1.0, Direction::LowerIsBetter)],
            );
            b.modules[0].module = ModuleRef {
                id: id.clone(),
                version: manifest.version.to_string(),
            };
            b.run.modules[0] = b.modules[0].module.clone();
            b.modules[0].context = json!({
                "connections":4, "object_sizes":[1024,65536,1048576], "measured_reps":5,
                "protocol":"HTTP/1.1", "tls_resumption":false,
                "latency_load_share":share, "latency_offered_rate_per_s": capacity * share
            })
            .as_object()
            .unwrap()
            .clone()
            .into();
            fingerprint_with(&mut b, &keys);
            index.record(&b, None).unwrap();
            b
        };
        let baseline = build(0.25, 4000.);
        let compare = |candidate: &Bundle| {
            index
                .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
                .unwrap()
                .unwrap()
        };
        let lower = build(0.125, 4000.);
        let mismatch = compare(&lower);
        assert_eq!(
            mismatch.comparability_status,
            ComparabilityStatus::Incomparable
        );
        assert!(mismatch
            .incomparable_reasons
            .iter()
            .any(|s| s.contains("latency_load_share")));
        let mut same_share = compare(&build(0.25, 2000.));
        assert!(same_share.comparable);
        // The index only knows the relative workload contract. A paired
        // latency claim needs the offers from both original bundles.
        let offer = WebOffer {
            offered_rate_per_s: 1000.,
            load_share: 0.25,
            successes_min: 298,
            successes_max: 300,
        };
        let available = |pair: &Comparison| {
            let metrics = pair.metric_summaries();
            assert_eq!(metrics[0]["ratio"], 1.0);
            metrics[0]["change_available"].as_bool().unwrap()
        };
        assert!(!available(&same_share));
        same_share.web_latency.baseline = Some(offer.clone());
        assert!(!available(&same_share));
        same_share.web_latency.candidate = Some(WebOffer {
            offered_rate_per_s: 500.,
            ..offer.clone()
        });
        assert!(!available(&same_share));
        same_share.web_latency.candidate = Some(WebOffer {
            load_share: 0.125,
            ..offer.clone()
        });
        assert!(!available(&same_share));
        same_share.web_latency.candidate = Some(WebOffer {
            successes_min: 299,
            ..offer
        });
        assert!(available(&same_share));
        same_share.comparable = false;
        assert!(!available(&same_share));
        let mut stale = lower.clone();
        stale.modules[0]
            .context
            .insert("latency_load_share".into(), json!(0.25));
        stale.sign(&AgentKey::generate().unwrap()).unwrap();
        index.record(&stale, None).unwrap();
        assert_eq!(
            compare(&stale).comparability_status,
            ComparabilityStatus::Unknown
        );
    }

    #[test]
    fn unmatched_web_offers_leave_capacity_and_unrelated_latency_visible() {
        let run = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("other", 1., Direction::HigherIsBetter)],
        );
        let mut pair = compare_pair(run.clone(), run);
        assert!(pair.comparable);
        for (module, key, visible) in [
            ("web.static", "latency.small_mean", false),
            ("web.static", "latency.small_p99", false),
            ("web.static", "requests.small_keepalive", true),
            ("storage.mixed", "latency.random_read_p99", true),
        ] {
            pair.metrics[0].module = module.into();
            pair.metrics[0].metric_key = key.into();
            assert_eq!(pair.metric_summaries()[0]["change_available"], visible);
        }
    }

    #[test]
    fn comparison_coverage_reports_each_conflict_and_missing_fact() {
        let counts = darcbench_report::EvidenceCounts {
            contract_checked_modules: 4,
            cpu_allocation_gaps: 2,
            system_inventory_gaps: 1,
            unresolved_storage_targets: 1,
            undersampled_storage_tails: 1,
            unresolved_storage_tails: 1,
            changed_comparability_modules: 1,
            unresolved_web_latencies: 1,
            ..Default::default()
        };
        let (mut conflicts, mut gaps) = (vec![], vec![]);
        comparison_evidence_gaps("candidate", &counts, &mut conflicts, &mut gaps);
        assert_eq!(conflicts.len(), 4);
        assert!(conflicts
            .iter()
            .any(|message| message.contains("100 operations")));
        assert_eq!(gaps.len(), 3);
        assert!(
            gaps[0].contains("CPU quota")
                && gaps[1].contains("system inventory")
                && gaps[2].contains("scratch device")
        );
        let common = BTreeMap::from([("threads".into(), 2.into())]);
        let mut current = common.clone();
        current.insert("cache_domains".into(), serde_json::json!({}));
        let (changed, missing) = fact_gaps("memory.bandwidth", &common, &current);
        assert!(changed.is_empty());
        assert_eq!(missing, ["cache_domains"]);
        current.insert("calibration_policy".into(), "confirm_threshold_v1".into());
        let (changed, missing) = fact_gaps("memory.bandwidth", &common, &current);
        assert_eq!(changed, ["calibration_policy"]);
        assert_eq!(missing, ["cache_domains"]);
    }

    #[test]
    fn storage_comparisons_distinguish_a_missing_binding_from_a_different_disk() {
        let index = RunIndex::in_memory().unwrap();
        let template = bundle(
            None,
            ResultState::Partial,
            vec![metric(
                "sequential_read.qd1",
                100.0,
                Direction::HigherIsBetter,
            )],
        );
        let record = |atime: &str, device: Option<&str>, direct: bool, legacy: bool| {
            let mut b = template.clone();
            b.run.run_id = RunId::try_new().unwrap();
            let m = &mut b.modules[0];
            m.module.id = ModuleId::new("storage.mixed").unwrap();
            m.module.version = if legacy { "3.1.1" } else { "3.1.2" }.into();
            b.run.modules[0] = m.module.clone();
            m.context
                .insert("filesystem".into(), serde_json::json!("ext4"));
            m.context.insert(
                "plan".into(),
                serde_json::json!({"fixture_bytes": 536870912, "direct_io":direct}),
            );
            let mut keys = vec![
                "module.version",
                "agent.build_target",
                "filesystem",
                "plan.fixture_bytes",
                "plan.direct_io",
            ];
            if !legacy {
                m.context.insert(
                    "scratch_mount".into(),
                    serde_json::json!({
                        "filesystem":"ext4","mount_options":[atime,"rw"],"super_options":["rw"],
                        "device":device.map(|name| serde_json::json!({
                            "name":name,"disk_bytes":4294967296_u64,"partition":null,
                            "start_bytes":0, "size_bytes":4294967296_u64,
                        }))
                    }),
                );
                keys.push("scratch_mount");
            }
            fingerprint_with(&mut b, &keys);
            index.record(&b, None).unwrap();
            b.run.run_id
        };
        let a = record("relatime", Some("vda"), true, false);
        let compare = |other: RunId| index.compare(a.as_str(), other.as_str()).unwrap().unwrap();
        assert!(compare(record("relatime", Some("vda"), true, false)).comparable);
        for legacy in [true, false] {
            let gap = compare(record("relatime", None, true, legacy));
            assert_eq!(gap.comparability_status, ComparabilityStatus::Unknown);
            assert!(gap.incomparable_reasons.is_empty());
            assert!(gap
                .comparability_unknown_reasons
                .iter()
                .any(|s| s.contains("scratch_mount")));
            let change = compare(record("relatime", None, false, legacy));
            assert_eq!(
                change.comparability_status,
                ComparabilityStatus::Incomparable
            );
            assert!(change
                .incomparable_reasons
                .iter()
                .any(|s| s.contains("plan.direct_io")));
            assert!(!change.comparability_unknown_reasons.is_empty());
        }
        for (id, key) in [
            (record("noatime", None, true, false), "scratch_mount"),
            (
                record("relatime", Some("vdb"), true, false),
                "scratch_mount.device",
            ),
        ] {
            let changed = compare(id);
            assert_eq!(
                changed.comparability_status,
                ComparabilityStatus::Incomparable
            );
            assert!(changed.incomparable_reasons.iter().any(|s| s.contains(key)));
        }
    }

    #[test]
    fn different_signed_workload_facts_name_the_changed_fact() {
        let index = RunIndex::in_memory().unwrap();
        let mut baseline = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        let mut candidate = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        baseline.modules[0]
            .context
            .insert("threads".into(), serde_json::json!(1));
        candidate.modules[0]
            .context
            .insert("threads".into(), serde_json::json!(2));
        fingerprint_with(&mut baseline, &["threads"]);
        fingerprint_with(&mut candidate, &["threads"]);
        for bundle in [&baseline, &candidate] {
            index.record(bundle, None).unwrap();
        }

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(
            comparison.comparability_status,
            ComparabilityStatus::Incomparable
        );
        assert_eq!(comparison.incomparable_reasons.len(), 1);
        assert!(comparison.incomparable_reasons[0].contains("threads"));
    }

    #[test]
    fn an_invalid_bundle_signature_cannot_authorise_a_fingerprint() {
        let index = RunIndex::in_memory().unwrap();
        let mut baseline = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        let mut candidate = bundle(
            Some(500.0),
            ResultState::Local,
            vec![metric("throughput", 100.0, Direction::HigherIsBetter)],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        fingerprint(&mut baseline);
        fingerprint(&mut candidate);
        candidate.scores.total = Some(501.0);
        assert!(candidate.verify_signature().is_err());
        for bundle in [&baseline, &candidate] {
            index.record(bundle, None).unwrap();
        }

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(
            comparison.comparability_status,
            ComparabilityStatus::Unknown
        );
        assert!(!comparison.comparable);
    }

    /// A retention window computed from an incomplete list would delete the
    /// wrong run, so `prune` refuses instead.
    ///
    /// `list` drops a row it cannot read, which is right for a page someone is
    /// looking at and wrong for an operation with no undo: the window is
    /// positional, so an invisible row shifts it and `--keep-last 2` keeps one.
    #[test]
    fn prune_refuses_rather_than_delete_from_a_partial_view() {
        let index = RunIndex::in_memory().unwrap();
        let runs_dir = std::env::temp_dir().join(format!(
            "darcbench-partial-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));

        let mut ids = Vec::new();
        for _ in 0..3 {
            let b = bundle(
                Some(1000.0),
                ResultState::Local,
                vec![metric("m", 1.0, Direction::HigherIsBetter)],
            );
            let dir = runs_dir.join(b.run.run_id.as_str());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("bundle.json"), b"{}").unwrap();
            index.record(&b, None).unwrap();
            ids.push(b.run.run_id.as_str().to_string());
        }

        // Make one row unreadable the way a schema change would: a value whose
        // type `row_to_run` cannot convert. SQLite's dynamic typing allows it.
        index
            .connection()
            .unwrap()
            .execute(
                "UPDATE runs SET duration_ms = 'not-a-number' WHERE run_id = ?1",
                [&ids[0]],
            )
            .unwrap();

        // The lenient path still works - a broken row must not blank the list.
        assert_eq!(
            index.list(usize::MAX).unwrap().len(),
            2,
            "list degrades to the rows it can read"
        );

        let outcome = index.prune(
            &runs_dir,
            RetentionPolicy {
                older_than_days: None,
                keep_last: Some(1),
            },
            false,
        );
        assert!(
            matches!(outcome, Err(IndexError::PartialView { unreadable: 1 })),
            "prune must refuse a partial view, got {outcome:?}"
        );
        for id in &ids {
            assert!(
                runs_dir.join(id).is_dir(),
                "a refused prune must delete nothing, but {id} is gone"
            );
        }

        let _ = std::fs::remove_dir_all(&runs_dir);
    }

    /// Two same-named categories built from different workloads are not the
    /// same measurement, and the comparison has to say so.
    ///
    /// The live case is Web: `php.runtime` is scored into it and exists only on
    /// a host with PHP installed, so two `web` runs on one machine can produce
    /// Web scores from different baskets while every other comparability fact
    /// matches.
    #[test]
    fn a_category_built_from_different_modules_is_not_comparable() {
        use darcbench_scoring::{CategoryKey, CategoryOutcome};

        let basket = |modules: &[&str]| CategoryOutcome {
            key: CategoryKey::Web,
            label: "Web".into(),
            score: 1000.0,
            weight: 0.2,
            metric_count: 4,
            modules: modules.iter().map(|m| m.to_string()).collect(),
        };

        let mut baseline = bundle(
            Some(1000.0),
            ResultState::Local,
            vec![metric("shared", 10.0, Direction::HigherIsBetter)],
        );
        baseline.scores.categories = vec![basket(&["php.runtime", "web.static"])];

        let mut candidate = bundle(
            Some(1000.0),
            ResultState::Local,
            vec![metric("shared", 10.0, Direction::HigherIsBetter)],
        );
        // Everything else about these two runs matches, so the basket is the
        // only thing that can make them incomparable.
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        candidate.scores.categories = vec![basket(&["web.static"])];

        let index = RunIndex::in_memory().unwrap();
        for b in [&baseline, &candidate] {
            index.record(b, None).unwrap();
        }

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();

        assert!(
            !comparison.comparable,
            "a differing basket must make the runs incomparable"
        );
        let reason = comparison
            .incomparable_reasons
            .iter()
            .find(|r| r.contains("Web"))
            .expect("the Web category must be named");
        assert!(
            reason.contains("php.runtime"),
            "the reason must name the workload that differs, not merely that one does: {reason}"
        );
        // The numbers are still produced. A comparison is labelled, never
        // withheld.
        assert_eq!(comparison.metrics.len(), 1);
    }

    /// A bundle written before the basket field existed records nothing, and
    /// "not recorded" must not be reported as "different".
    ///
    /// Otherwise every comparison between a run made before this field and one
    /// made after it - the most common comparison there is, for a while - would
    /// claim the categories were computed from different workloads, and say one
    /// of them used no modules at all.
    #[test]
    fn an_unrecorded_basket_is_not_a_difference() {
        use darcbench_scoring::{CategoryKey, CategoryOutcome};
        let mut baseline = bundle(
            Some(1000.0),
            ResultState::Local,
            vec![metric("shared", 10.0, Direction::HigherIsBetter)],
        );
        // As `#[serde(default)]` leaves it when an older bundle is read.
        baseline.scores.categories = vec![CategoryOutcome {
            key: CategoryKey::Web,
            label: "Web".into(),
            score: 1000.0,
            weight: 0.2,
            metric_count: 4,
            modules: vec![],
        }];
        let mut candidate = bundle(
            Some(1000.0),
            ResultState::Local,
            vec![metric("shared", 10.0, Direction::HigherIsBetter)],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        candidate.scores.categories = vec![CategoryOutcome {
            key: CategoryKey::Web,
            label: "Web".into(),
            score: 1000.0,
            weight: 0.2,
            metric_count: 4,
            modules: vec!["web.static".to_string()],
        }];
        fingerprint(&mut baseline);
        fingerprint(&mut candidate);

        let index = RunIndex::in_memory().unwrap();
        for b in [&baseline, &candidate] {
            index.record(b, None).unwrap();
        }
        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(
            comparison.comparability_status,
            ComparabilityStatus::Unknown
        );
        assert!(comparison.incomparable_reasons.is_empty());
        assert!(comparison
            .comparability_unknown_reasons
            .iter()
            .any(|s| s.contains("unrecorded")));
    }

    /// Two runs whose baskets agree stay comparable.
    #[test]
    fn an_identical_basket_is_not_a_reason_to_refuse() {
        use darcbench_scoring::{CategoryKey, CategoryOutcome};
        let basket = CategoryOutcome {
            key: CategoryKey::Web,
            label: "Web".into(),
            score: 1000.0,
            weight: 0.2,
            metric_count: 4,
            modules: vec!["web.static".to_string()],
        };
        let mut baseline = bundle(
            Some(1000.0),
            ResultState::Local,
            vec![metric("shared", 10.0, Direction::HigherIsBetter)],
        );
        baseline.scores.categories = vec![basket.clone()];
        let mut candidate = bundle(
            Some(1000.0),
            ResultState::Local,
            vec![metric("shared", 12.0, Direction::HigherIsBetter)],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        candidate.scores.categories = vec![basket];
        fingerprint(&mut baseline);
        fingerprint(&mut candidate);

        let index = RunIndex::in_memory().unwrap();
        for b in [&baseline, &candidate] {
            index.record(b, None).unwrap();
        }
        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert!(
            comparison.comparable,
            "{:?}",
            comparison.incomparable_reasons
        );
    }

    /// Metrics only one side has are named. A comparison that silently drops
    /// them looks complete while describing a subset.
    #[test]
    fn metrics_present_in_only_one_run_are_named_not_dropped() {
        let index = RunIndex::in_memory().unwrap();
        let baseline = bundle(
            None,
            ResultState::Local,
            vec![
                metric("shared", 10.0, Direction::HigherIsBetter),
                metric("baseline_only", 1.0, Direction::HigherIsBetter),
                metric("zero", 0.0, Direction::HigherIsBetter),
            ],
        );
        let mut candidate = bundle(
            None,
            ResultState::Local,
            vec![
                metric("shared", 20.0, Direction::HigherIsBetter),
                metric("candidate_only", 1.0, Direction::HigherIsBetter),
                metric("zero", 5.0, Direction::HigherIsBetter),
            ],
        );
        candidate.run.environment_digest = baseline.run.environment_digest.clone();
        index.record(&baseline, None).unwrap();
        index.record(&candidate, None).unwrap();

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(comparison.metrics.len(), 1);
        assert_eq!(comparison.metrics[0].metric_key, "shared");
        assert_eq!(comparison.unmatched.len(), 3, "{:?}", comparison.unmatched);
        assert!(comparison
            .unmatched
            .iter()
            .any(|u| u.contains("baseline_only")));
        assert!(comparison
            .unmatched
            .iter()
            .any(|u| u.contains("candidate_only")));
        assert!(
            comparison.unmatched.iter().any(|u| u.contains("zero")),
            "a zero baseline has no ratio and must be said so rather than divided by"
        );
    }

    /// Different machines still compare, and say so.
    #[test]
    fn a_comparison_across_machines_is_produced_and_labelled() {
        let index = RunIndex::in_memory().unwrap();
        let baseline = bundle(
            Some(100.0),
            ResultState::Local,
            vec![metric("shared", 10.0, Direction::HigherIsBetter)],
        );
        let mut candidate = bundle(
            Some(200.0),
            ResultState::Local,
            vec![metric("shared", 20.0, Direction::HigherIsBetter)],
        );
        candidate.run.environment_digest = "sha256:a-different-machine".into();
        index.record(&baseline, None).unwrap();
        index.record(&candidate, None).unwrap();

        let comparison = index
            .compare(baseline.run.run_id.as_str(), candidate.run.run_id.as_str())
            .unwrap()
            .unwrap();
        assert!(!comparison.comparable);
        assert!(comparison.incomparable_reasons[0].contains("machines"));
        let across = index
            .compare_scoped(
                baseline.run.run_id.as_str(),
                candidate.run.run_id.as_str(),
                ComparisonScope::CrossHost,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            across.incomparable_reasons,
            comparison.incomparable_reasons[1..]
        );
        assert_eq!(
            across.comparability_unknown_reasons,
            comparison.comparability_unknown_reasons
        );
        assert_eq!(
            comparison.metrics.len(),
            1,
            "the comparison is still produced; it is labelled, not withheld"
        );
    }

    #[test]
    fn comparing_an_unknown_run_is_none_not_an_error() {
        let index = RunIndex::in_memory().unwrap();
        assert!(index
            .compare("run_deadbeef", "run_cafebabe")
            .unwrap()
            .is_none());
    }

    /// The index is disposable: everything in it can be rebuilt from the
    /// bundles, which is what makes losing it a rebuild rather than a loss.
    #[test]
    fn reconcile_rebuilds_from_the_bundles_and_forgets_deleted_runs() {
        let root = std::env::temp_dir().join(format!(
            "darcbench-index-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let runs = root.join("runs");
        crate::config::prepare_state_dir(&root).unwrap();
        crate::config::ensure_private_directory(&runs).unwrap();
        let mut bundle = bundle(
            Some(321.0),
            ResultState::Local,
            vec![metric("single", 5.0, Direction::HigherIsBetter)],
        );
        bundle.sign(&AgentKey::generate().unwrap()).unwrap();
        let dir = runs.join(bundle.run.run_id.as_str());
        crate::config::create_private_directory(&dir).unwrap();
        crate::artifacts::write_new(
            &dir.join("bundle.json"),
            &serde_json::to_vec(&bundle).unwrap(),
        )
        .unwrap();

        // A directory that is not a run id, and a run with no bundle yet: both
        // are ordinary and neither may end up in the index.
        crate::config::create_private_directory(&runs.join("not-a-run-id")).unwrap();
        crate::config::create_private_directory(&runs.join("run_00000000000000000000000000000000"))
            .unwrap();

        let index = RunIndex::in_memory().unwrap();
        let outcome = index.reconcile(&runs).unwrap();
        assert_eq!(outcome.indexed, vec![bundle.run.run_id.to_string()]);
        assert_eq!(index.count().unwrap(), 1);
        assert_eq!(index.list(10).unwrap()[0].total_score, Some(321.0));

        // A second pass changes nothing: reconcile has to be idempotent, or
        // every startup would rewrite the whole index.
        assert!(index.reconcile(&runs).unwrap().is_noop());

        // An operator clearing space must not leave a list full of runs that no
        // longer exist.
        std::fs::remove_dir_all(&dir).unwrap();
        let outcome = index.reconcile(&runs).unwrap();
        assert_eq!(outcome.forgotten, vec![bundle.run.run_id.to_string()]);
        assert_eq!(index.count().unwrap(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A live-recorded row must not claim to be current forever.
    #[test]
    fn a_bundle_replaced_after_it_was_recorded_is_re_read_not_trusted() {
        // The defect: `record` stored no file identity for a normally completed
        // run, and `is_current` read that missing identity as "current". The row
        // then described the bundle for the life of the index, so a bundle
        // edited or replaced later kept serving its old verdict and metrics -
        // and `prune`, which refuses to delete an `Invalid` run, would consult
        // that stale row and delete a bundle that had since become invalid.
        let root = std::env::temp_dir().join(format!(
            "darcbench-index-stale-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let runs = root.join("runs");
        crate::config::prepare_state_dir(&root).unwrap();
        crate::config::ensure_private_directory(&runs).unwrap();

        let key = AgentKey::generate().unwrap();
        let mut first = bundle(
            Some(100.0),
            ResultState::Local,
            vec![metric("single", 1.0, Direction::HigherIsBetter)],
        );
        first.sign(&key).unwrap();
        let dir = runs.join(first.run.run_id.as_str());
        crate::config::create_private_directory(&dir).unwrap();
        let path = dir.join("bundle.json");
        crate::artifacts::write_new(&path, &serde_json::to_vec(&first).unwrap()).unwrap();

        // Recorded the way a finished run is: straight from memory, with the
        // path of the file just written.
        let index = RunIndex::in_memory().unwrap();
        index
            .record(&first, Some(&path.metadata().unwrap()))
            .unwrap();
        assert_eq!(index.list(10).unwrap()[0].total_score, Some(100.0));

        // Nothing changed on disk, so reconciliation must not re-read it.
        assert!(
            index.reconcile(&runs).unwrap().is_noop(),
            "an unchanged bundle was re-read; reconcile is no longer idempotent"
        );

        // Now the bundle on disk is replaced, keeping the same run id.
        let mut replaced = bundle(
            Some(999.0),
            ResultState::Invalid,
            vec![metric("single", 2.0, Direction::HigherIsBetter)],
        );
        replaced.run.run_id = first.run.run_id.clone();
        replaced.sign(&key).unwrap();
        // Written until its identity actually differs. Size alone would do
        // here, but a same-size edit within one mtime tick is exactly the case
        // a naive check misses, so the test does not rely on the timing.
        std::fs::write(&path, serde_json::to_vec_pretty(&replaced).unwrap()).unwrap();

        let outcome = index.reconcile(&runs).unwrap();
        assert!(
            !outcome.is_noop(),
            "the replaced bundle was not noticed: the row still claims to be current"
        );
        let row = &index.list(10).unwrap()[0];
        assert_eq!(row.result_state, ResultState::Invalid);
        assert_eq!(row.bundle_digest, replaced.digest().unwrap());
        assert!(
            row.total_score.is_none(),
            "an invalid total remained visible"
        );
        assert!(!row.total_is_standard);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reconciliation_repairs_a_damaged_projection_with_an_unchanged_signed_file() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&root).unwrap();
        let runs = root.join("runs");
        crate::config::ensure_private_directory(&runs).unwrap();
        let mut b = bundle(Some(321.0), ResultState::Local, Vec::new());
        b.sign(&AgentKey::generate().unwrap()).unwrap();
        let id = b.run.run_id.as_str();
        let dir = runs.join(id);
        crate::config::create_private_directory(&dir).unwrap();
        let path = dir.join("bundle.json");
        let signed = serde_json::to_vec(&b).unwrap();
        crate::artifacts::write_new(&path, &signed).unwrap();
        let index = RunIndex::in_memory().unwrap();
        assert_eq!(index.reconcile(&runs).unwrap().indexed, [id]);
        let expected = index.get(id).unwrap().unwrap();
        for edit in [
            "UPDATE runs SET modules='{'",
            "UPDATE runs SET duration_ms='unavailable'",
            "UPDATE runs SET profile=X'00'",
            "UPDATE runs SET started_at='unknown'",
            "UPDATE runs SET bundle_identity=X'00'",
        ] {
            index.connection().unwrap().execute(edit, []).unwrap();
            assert!(index.list(20).unwrap().is_empty());
            let repaired = index.reconcile(&runs).unwrap();
            assert_eq!(repaired.indexed, [id]);
            assert!(repaired.unreadable.is_empty());
            assert_eq!(index.get(id).unwrap().unwrap(), expected);
            assert!(index.reconcile(&runs).unwrap().is_noop());
        }
        assert_eq!(std::fs::read(&path).unwrap(), signed);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_cache_keys_are_counted_without_becoming_paths() {
        let index = RunIndex::in_memory().unwrap();
        let b = bundle(None, ResultState::Local, Vec::new());
        index.record(&b, None).unwrap();
        index
            .connection()
            .unwrap()
            .execute("UPDATE runs SET run_id='unknown key'", [])
            .unwrap();
        let missing = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        let outcome = index.reconcile(&missing).unwrap();
        assert_eq!(outcome.invalid_keys, 1);
        assert!(!outcome.is_noop());
        assert!(outcome.forgotten.is_empty());
        assert_eq!(index.count().unwrap(), 1);
        assert!(!missing.exists());
    }

    #[test]
    fn older_cache_waits_for_signature_check_even_when_the_file_identity_matches() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&root).unwrap();
        let runs = root.join("runs");
        crate::config::ensure_private_directory(&runs).unwrap();
        let key = AgentKey::generate().unwrap();
        let mut b = bundle(Some(123.0), ResultState::Local, Vec::new());
        b.sign(&key).unwrap();
        let id = b.run.run_id.as_str();
        let dir = runs.join(id);
        crate::config::create_private_directory(&dir).unwrap();
        let path = dir.join("bundle.json");
        let signed = serde_json::to_vec(&b).unwrap();
        crate::artifacts::write_new(&path, &signed).unwrap();
        let db = root.join(INDEX_FILE);
        let index = RunIndex::open(db.clone()).unwrap();
        index.reconcile(&runs).unwrap();
        let score = || RunIndex::cached_runs(db.clone(), 1).unwrap()[0].total_score;
        let legacy = || {
            let identity = file_identity(&path).unwrap();
            let previous = identity.strip_prefix(CHECKED_IDENTITY).unwrap();
            index
                .connection()
                .unwrap()
                .execute(
                    "UPDATE runs SET bundle_identity=?1, total_score=999, total_is_standard=1",
                    [previous],
                )
                .unwrap();
            let row = RunIndex::cached_runs(db.clone(), 1).unwrap().remove(0);
            assert_eq!(row.run_id, id);
            assert!(row.total_score.is_none() && !row.total_is_standard);
        };
        assert_eq!(score(), Some(123.0));
        legacy();
        assert_eq!(index.reconcile(&runs).unwrap().indexed, [id]);
        assert_eq!(score(), Some(123.0));
        assert!(index.reconcile(&runs).unwrap().is_noop());

        // A previous writer could also have indexed a readable edit.
        b.scores.total = Some(999.0);
        let edited = serde_json::to_vec(&b).unwrap();
        std::fs::write(&path, &edited).unwrap();
        legacy();
        let outcome = index.reconcile(&runs).unwrap();
        assert_eq!(outcome.unreadable, [id]);
        assert_eq!(outcome.forgotten, [id]);
        assert!(index.get(id).unwrap().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), edited);
        std::fs::write(&path, &signed).unwrap();
        assert_eq!(index.reconcile(&runs).unwrap().indexed, [id]);
        assert_eq!(score(), Some(123.0));
        drop(index);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restored_timestamps_and_unreadable_files_do_not_resurrect_old_scores() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&root).unwrap();
        let runs = root.join("runs");
        crate::config::ensure_private_directory(&runs).unwrap();
        let key = AgentKey::generate().unwrap();
        let mut original = bundle(Some(321.0), ResultState::Local, Vec::new());
        original.sign(&key).unwrap();
        let id = original.run.run_id.to_string();
        let dir = runs.join(&id);
        crate::config::create_private_directory(&dir).unwrap();
        let path = dir.join("bundle.json");
        let bytes = serde_json::to_vec(&original).unwrap();
        crate::artifacts::write_new(&path, &bytes).unwrap();
        let index = RunIndex::in_memory().unwrap();
        index.reconcile(&runs).unwrap();
        assert_eq!(index.get(&id).unwrap().unwrap().total_score, Some(321.0));

        // Restoring a file can preserve its exact size and modification time.
        original.scores.total = Some(123.0);
        original.sign(&key).unwrap();
        let replacement = serde_json::to_vec(&original).unwrap();
        assert_eq!(bytes.len(), replacement.len());
        let incoming = dir.join("replacement");
        crate::artifacts::write_new(&incoming, &replacement).unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        std::fs::File::open(&incoming)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(incoming, &path).unwrap();
        assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        assert_eq!(index.reconcile(&runs).unwrap().indexed, [id.as_str()]);
        assert_eq!(index.get(&id).unwrap().unwrap().total_score, Some(123.0));

        let mut extended = serde_json::to_value(&original).unwrap();
        extended["meta"]["annotation"] = true.into();
        for broken in [
            bytes[..100].to_vec(),
            serde_json::to_vec(&extended).unwrap(),
            {
                original.scores.total = Some(999.0);
                serde_json::to_vec(&original).unwrap()
            },
            {
                original.signature = None;
                serde_json::to_vec(&original).unwrap()
            },
        ] {
            std::fs::write(&path, &broken).unwrap();
            let outcome = index.reconcile(&runs).unwrap();
            assert_eq!(outcome.unreadable, [id.as_str()]);
            assert_eq!(outcome.forgotten, [id.as_str()]);
            assert!(index.get(&id).unwrap().is_none());
            assert_eq!(std::fs::read(&path).unwrap(), broken);
            assert_eq!(index.reconcile(&runs).unwrap().unreadable, [id.as_str()]);
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(index.reconcile(&runs).unwrap().indexed, [id.as_str()]);
            assert_eq!(index.get(&id).unwrap().unwrap().total_score, Some(321.0));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Retention never deletes evidence of a failure, and never deletes
    /// anything at all without being told what to select.
    #[test]
    fn a_failed_index_delete_keeps_the_filesystem_outcome_visible() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        crate::config::prepare_state_dir(&root).unwrap();
        let key = AgentKey::load_or_create(&root.join("agent.key")).unwrap();
        let manager = crate::runner::RunManager::new(root.clone(), std::sync::Arc::new(key));
        let old = manager.publish_test_run(60);
        let newest = manager.publish_test_run(0);
        let index = manager.index();
        index
            .connection()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON runs
             BEGIN SELECT RAISE(ABORT, 'test index failure'); END;",
            )
            .unwrap();
        let outcome = index
            .prune(
                &root.join("runs"),
                RetentionPolicy {
                    keep_last: Some(1),
                    older_than_days: None,
                },
                false,
            )
            .unwrap();
        assert!(!manager.run_dir(&old).exists());
        assert!(manager.run_dir(&newest).exists());
        assert!(index.get(old.as_str()).unwrap().is_some());
        drop(manager);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].0, old.to_string());
        assert!(outcome.failed[0].1.contains("test index failure"));
        assert_eq!(outcome.removed, [old.to_string()]);
        assert!(outcome.bytes_freed > 0);
        for json in [false, true] {
            let mut output = Vec::new();
            let status =
                crate::report_prune(&crate::Style::new(false), &outcome, true, json, &mut output)
                    .unwrap();
            assert_eq!(status, 1);
            if json {
                let document: serde_json::Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(document["removed"][0], old.as_str());
                assert_eq!(document["failed"][0]["run_id"], old.as_str());
                assert_eq!(document["bytes_freed"], outcome.bytes_freed);
            }
        }
    }

    #[test]
    fn pruning_keeps_invalid_runs_and_refuses_an_empty_policy() {
        let root = std::env::temp_dir().join(format!(
            "darcbench-prune-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let runs = root.join("runs");
        crate::config::prepare_state_dir(&root).unwrap();
        crate::config::ensure_private_directory(&runs).unwrap();

        let key = AgentKey::load_or_create(&root.join("agent.key")).unwrap();
        let index = RunIndex::in_memory().unwrap();
        let mut ids = Vec::new();
        for (position, state) in [
            ResultState::Local,
            ResultState::Invalid,
            ResultState::Local,
            ResultState::Local,
        ]
        .into_iter()
        .enumerate()
        {
            let mut b = bundle(Some(1.0), state, vec![]);
            // Newest first in `list`, so descending timestamps make the order
            // deterministic regardless of how fast the loop runs.
            b.run.finished_at = darcbench_protocol::Timestamp::now()
                .checked_sub(std::time::Duration::from_secs(position as u64 * 60))
                .unwrap();
            let dir = runs.join(b.run.run_id.as_str());
            crate::config::create_private_directory(&dir).unwrap();
            b.sign(&key).unwrap();
            crate::artifacts::write_new(&dir.join("bundle.json"), &serde_json::to_vec(&b).unwrap())
                .unwrap();
            index.record(&b, None).unwrap();
            ids.push(b.run.run_id.to_string());
        }

        // No policy selects nothing, whatever is on disk.
        let nothing = index
            .prune(&runs, RetentionPolicy::default(), false)
            .unwrap();
        assert_eq!(nothing, PruneOutcome::default());
        assert_eq!(index.count().unwrap(), 4);

        // A dry run reports and touches nothing.
        let policy = RetentionPolicy {
            older_than_days: None,
            keep_last: Some(1),
        };
        let planned = index.prune(&runs, policy, true).unwrap();
        assert_eq!(planned.removed.len(), 2, "{planned:?}");
        assert_eq!(planned.retained_as_evidence, vec![ids[1].clone()]);
        assert_eq!(index.count().unwrap(), 4, "a dry run must delete nothing");
        assert!(runs.join(&ids[3]).exists());

        let done = index.prune(&runs, policy, false).unwrap();
        assert_eq!(done.removed, planned.removed);
        assert_eq!(index.count().unwrap(), 2, "the invalid run is kept");
        assert!(runs.join(&ids[0]).exists(), "the newest run is kept");
        assert!(
            runs.join(&ids[1]).exists(),
            "an invalid run's directory must survive too, not only its row"
        );
        assert!(!runs.join(&ids[3]).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A database from a future agent is refused rather than half-read.
    #[test]
    fn a_newer_schema_is_refused_not_guessed_at() {
        let connection = Connection::open_in_memory().unwrap();
        RunIndex::prepare(&connection, Path::new(":memory:")).unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let error = RunIndex::prepare(&connection, Path::new(":memory:")).unwrap_err();
        assert!(
            matches!(error, IndexError::FutureSchema { .. }),
            "got {error:?}"
        );
        assert!(error.to_string().contains("source of truth"));
    }

    #[test]
    fn a_legacy_index_migrates_once_and_carries_an_application_id() {
        let db = Connection::open_in_memory().unwrap();
        let path = Path::new(":memory:");
        RunIndex::prepare(&db, path).unwrap();
        db.execute_batch(
            "DROP TABLE module_comparability;
            ALTER TABLE runs DROP COLUMN workload_profile;
            ALTER TABLE runs DROP COLUMN cycle_target_minutes;
            PRAGMA application_id = 0;
            PRAGMA user_version = 3;",
        )
        .unwrap();
        RunIndex::prepare(&db, path).unwrap();
        RunIndex::prepare(&db, path).unwrap();
        assert_eq!(
            RunIndex::inspect_schema(&db, path, false).unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(
            db.pragma_query_value(None, "application_id", |r| r.get::<_, i64>(0))
                .unwrap(),
            APPLICATION_ID
        );
        db.prepare(&format!("SELECT {COLUMNS} FROM runs")).unwrap();
    }
}
