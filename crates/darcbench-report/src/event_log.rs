//! Verify a local event stream against its signed bundle.
//!
//! A bundle commits to the ordered DCJ/1 envelopes through score.final.
//! The two following notifications contain information about the signed
//! result itself. They can be cross-checked but their clocks are unsigned.

use darcbench_inventory::TelemetrySnapshot;
use darcbench_protocol::events::{
    Envelope, Event, ModuleSampleEvent, PreflightCompleted, RunCompleted, ScoreEvent,
};
use darcbench_protocol::metrics::ModuleStatus;
use darcbench_protocol::{Profile, RunState};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::io::{BufRead, Read};

use crate::evidence::{stream, KernelContract};
use crate::{bundle::COMPARABILITY_CONTEXT_KEY, Bundle};

mod external;
mod replay;
mod tail;
mod telemetry;
mod timeline;
#[cfg(test)]
use crate::TelemetrySummary;
pub use external::{ExternalActivity, ExternalGroup, ExternalMaximum, ExternalThreshold};
pub use replay::{prepare_replay, PreparedReplay};
pub use tail::RecordingTail;
#[cfg(test)]
use telemetry::{thermal_stop_consistent, valid_counter_intervals};
pub use timeline::{CycleRssComparison, ObservedRange, TelemetryTimeline, TickGap, TimeWindow};

// A corrupt stream without a newline must not consume the entire log in
// one allocation. This applies per envelope, independently of run duration.
const MAX_EVENT_BYTES: usize = 16 << 20;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LogError {
    #[error("bundle signature is invalid")]
    Signature,
    #[error("could not read the event log at line {0}")]
    Read(usize),
    #[error("invalid event at line {0}")]
    Event(usize),
    #[error("event exceeds the 16 MiB verification limit at line {0}")]
    TooLarge(usize),
    #[error("event count differs from the declared prefix and two notifications")]
    Count,
    #[error("event digest differs from the signed prefix")]
    Digest,
    #[error("the prefix does not finish with the signed score")]
    Score,
    #[error("the provisional score sequence disagrees with completed attempts")]
    Provisional,
    #[error("inconsistent report or terminal notification")]
    Terminal,
    #[error("attempts differ from the signed module results")]
    Attempts,
    #[error("the preflight sequence is inconsistent with the recorded run")]
    Preflight,
    #[error("storage reservations disagree with the signed preflight")]
    StorageBudget,
    #[error("telemetry differs from the signed summary")]
    Telemetry,
    #[error("cycle observations differ from the signed diagnosis")]
    Diagnosis,
}

/// A verified stream for replay. Historical agents lacked the coverage
/// counters used to reconstruct a current telemetry summary.
#[derive(Debug)]
pub struct VerifiedLog {
    pub events: Vec<Envelope>,
    pub telemetry_recomputed: bool,
}

/// Evidence checked without retaining the events for subsequent replay.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedSummary {
    pub events: usize,
    pub telemetry_recomputed: bool,
    /// Computed locally from the signed bundle and matched to report.generated.
    pub bundle_digest: String,
    /// Derived only after verifying the entire log and its signed windows.
    pub agent_rss_by_cycle: Vec<CycleRss>,
    /// Non-empty, schedule-checked sample prefixes outside completed results.
    pub interrupted_streams: Vec<InterruptedStream>,
}

/// Locate a failed or cancelled attempt's last sample in the signed log.
/// Counts describe emitted events. A zero can mark a failed invocation.
/// No values from this prefix are estimates or inputs to the score.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct InterruptedStream {
    pub module: darcbench_protocol::ModuleId,
    pub cycle: u32,
    pub status: ModuleStatus,
    pub warmup_events: usize,
    pub measured_events: usize,
    pub zero_values: usize,
    pub last_seq: u64,
    pub last_metric: String,
    pub last_rep: u32,
    pub last_warmup: bool,
}

/// A window with missing ticks stays in place. The sampled range describes
/// all agent activity during this cycle, including retained evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CycleRss {
    pub cycle: u32,
    pub ticks: usize,
    pub observed: Option<crate::bundle::AgentRss>,
}

/// Verify an in-memory log for full replay.
pub fn verify(bundle: &Bundle, raw: &str) -> Result<VerifiedLog, LogError> {
    verify_replay(bundle, raw.as_bytes(), None)
}

/// Verify the entire log while retaining only events after the last ID the
/// client received. Even an empty replay requires a valid signed prefix and
/// both terminal notifications before it can be returned.
pub fn verify_replay(
    bundle: &Bundle,
    reader: impl BufRead,
    after: Option<u64>,
) -> Result<VerifiedLog, LogError> {
    let mut events = Vec::new();
    let summary = check_stream(Authenticated::new(bundle)?, reader, |event, _| {
        if after.is_none_or(|id| event.seq > id) {
            events.push(event);
        }
    })?;
    Ok(VerifiedLog {
        events,
        telemetry_recomputed: summary.telemetry_recomputed,
    })
}

/// The CLI needs only a verdict. Fold counters on arrival and keep only the
/// inputs to the signed diagnosis and the current attempt's observations.
pub fn verify_reader(
    bundle: &Bundle,
    reader: impl std::io::BufRead,
) -> Result<VerifiedSummary, LogError> {
    check_stream(Authenticated::new(bundle)?, reader, |_, _| {})
}

/// Check the bundle and its event stream together. Both results are
/// independent of rank eligibility. A signature failure stops the reader
/// before its first read, even for a historical or interrupted run.
pub fn verify_recording(
    bundle: &Bundle,
    reader: impl BufRead,
) -> (crate::ValidationOutcome, Result<VerifiedSummary, LogError>) {
    let outcome = crate::verify_offline(bundle);
    let log = if outcome.signature_valid == Some(true) {
        check_stream(Authenticated(bundle), reader, |_, _| {})
    } else {
        Err(LogError::Signature)
    };
    (outcome, log)
}

impl crate::AuthenticatedBundle {
    /// Check a log against this exact immutable bundle. The signed prefix,
    /// terminal digest, telemetry and score checks still run on every call.
    pub fn verify_recording(
        &self,
        reader: impl BufRead,
    ) -> (crate::ValidationOutcome, Result<VerifiedSummary, LogError>) {
        let outcome = self.verify_offline();
        let log = check_stream(Authenticated(self), reader, |_, _| {});
        (outcome, log)
    }
}

/// The immutable borrow binds the signature check to the exact content
/// that the reader will use. Callers cannot supply a verdict or a digest.
struct Authenticated<'a>(&'a Bundle);

impl<'a> Authenticated<'a> {
    fn new(bundle: &'a Bundle) -> Result<Self, LogError> {
        bundle.verify_signature().map_err(|_| LogError::Signature)?;
        Ok(Self(bundle))
    }
}

fn check_stream(
    Authenticated(bundle): Authenticated<'_>,
    mut reader: impl std::io::BufRead,
    mut retain: impl FnMut(Envelope, &[u8]),
) -> Result<VerifiedSummary, LogError> {
    let prefix = usize::try_from(bundle.run.event_count).map_err(|_| LogError::Count)?;
    let expected = prefix.checked_add(2).ok_or(LogError::Count)?;
    if prefix == 0 {
        return Err(LogError::Count);
    }
    let current = bundle.run.workload_profile.is_some();
    let mut digest = crate::canonical::StreamDigest::default();
    let mut review = telemetry::Review::default();
    let mut ticks = 0;
    let mut attempts = Attempts::default();
    let mut semantic = Ok(());
    let mut bundle_digest = None;
    let mut previous = 0;
    let mut line = Vec::new();
    let mut encoded = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(MAX_EVENT_BYTES as u64 + 2)
            .read_until(b'\n', &mut line)
            .map_err(|_| LogError::Read(count + 1))?
            == 0
        {
            break;
        }
        let i = count;
        if i >= expected {
            return Err(LogError::Count);
        }
        count += 1;
        let json = line.strip_suffix(b"\n").unwrap_or(&line);
        let json = json.strip_suffix(b"\r").unwrap_or(json);
        if json.len() > MAX_EVENT_BYTES {
            return Err(LogError::TooLarge(count));
        }
        let invalid = |_| LogError::Event(count);
        // Hash every field on the wire before projecting into today's typed
        // event. Unknown or historically omitted fields matter to the digest.
        let value = crate::input::event_value(&line).map_err(invalid)?;
        if i < prefix {
            encoded.clear();
            serde_json::to_writer(&mut encoded, &value).map_err(invalid)?;
            digest.update(&encoded);
            digest.update(b"\n");
        }
        let event: Envelope = serde_json::from_value(value).map_err(invalid)?;
        if event.run_id != bundle.run.run_id
            || event.protocol != bundle.meta.protocol
            || event.seq != i as u64
            || event.mono_ms < previous
        {
            return Err(LogError::Event(count));
        }
        previous = event.mono_ms;
        if let Event::ModuleTelemetry(sample) = &event.event {
            if ticks < bundle.telemetry.samples {
                if current {
                    review.observe(bundle, ticks, &TelemetrySnapshot::from(sample.as_ref()));
                }
                ticks += 1;
            } else if semantic.is_ok() {
                semantic = Err(LogError::Telemetry);
            }
        }
        // Finish checking the wire digest even after a semantic mismatch.
        // Corruption must never be diagnosed as a validly signed inconsistency.
        if semantic.is_ok() {
            if current && i < prefix {
                semantic = attempts.observe(bundle, &event);
            }
            if i >= prefix - 1 {
                semantic = semantic
                    .and_then(|()| check_end(bundle, &event, i, prefix, &mut bundle_digest));
            }
        }
        retain(event, &line);
    }
    if count != expected {
        return Err(LogError::Count);
    }
    if format!("sha256:{}", hex::encode(digest.finish())) != bundle.run.events_digest {
        return Err(LogError::Digest);
    }
    semantic?;
    if ticks != bundle.telemetry.samples || !bundle.telemetry_consistent() {
        return Err(LogError::Telemetry);
    }
    let agent_rss_by_cycle = if current {
        let mut declarations = attempts
            .preflight
            .iter()
            .flat_map(|(_, preflight)| &preflight.findings)
            .filter(|finding| finding.check == "cpu.core_channels");
        let cores = declarations.next().is_some_and(|finding| !finding.blocking);
        if declarations.next().is_some() || !review.matches_core_source(cores) {
            return Err(LogError::Telemetry);
        }
        attempts.finish(bundle)?;
        review.finish(bundle)?
    } else {
        Vec::new()
    };
    Ok(VerifiedSummary {
        agent_rss_by_cycle,
        interrupted_streams: attempts.interrupted_streams,
        bundle_digest: bundle_digest.ok_or(LogError::Terminal)?,
        events: count,
        telemetry_recomputed: current,
    })
}

fn check_end(
    bundle: &Bundle,
    event: &Envelope,
    i: usize,
    prefix: usize,
    bundle_digest: &mut Option<String>,
) -> Result<(), LogError> {
    if i < prefix {
        return match &event.event {
            Event::ScoreFinal(score) if *score == bundle.scores.to_event(false) => Ok(()),
            _ => Err(LogError::Score),
        };
    }
    if i == prefix {
        let Event::ReportGenerated(report) = &event.event else {
            return Err(LogError::Terminal);
        };
        let computed = bundle.digest().map_err(|_| LogError::Terminal)?;
        if report.bundle_sha256 != computed
            || (bundle.run.workload_profile.is_some()
                && (report.formats != ["json", "html"]
                    || report.bytes != bundle.pretty_json_len().map_err(|_| LogError::Terminal)?))
        {
            return Err(LogError::Terminal);
        }
        *bundle_digest = Some(computed);
    } else if !matches!(&event.event, Event::RunCompleted(end) if matches_terminal(bundle, end, i, event.mono_ms))
    {
        return Err(LogError::Terminal);
    }
    Ok(())
}

fn duration_matches(recorded: u64, notified: u64, emitted: u64, legacy: bool) -> bool {
    // In 0.2 the agent read the monotonic clock a second time after signing
    // and writing the result, immediately before emitting run.completed.
    // Both deadlines must bracket that second reading. Current agents copy
    // the exact signed measurement duration into the notification.
    (recorded..=emitted).contains(&notified) && (legacy || notified == recorded)
}

fn matches_terminal(bundle: &Bundle, end: &RunCompleted, seq: usize, emitted_ms: u64) -> bool {
    let completed = bundle
        .modules
        .iter()
        .filter(|m| matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded))
        .count();
    let failed = bundle
        .modules
        .iter()
        .filter(|m| m.status == ModuleStatus::Failed)
        .count();
    end.final_seq == seq as u64
        && end.state == bundle.run.state
        && end.verdict == bundle.verdict
        && duration_matches(
            bundle.run.duration_ms,
            end.duration_ms,
            emitted_ms,
            bundle.run.workload_profile.is_none(),
        )
        && end.modules_completed as usize == completed
        && end.modules_failed as usize == failed
}

#[derive(Default, Clone, Copy)]
enum Stage {
    #[default]
    Idle,
    Queued,
    Preparing,
    Warmup,
    Measuring(u64),
}

/// A harness reports each sample after the timed invocation returns and
/// before calling the next one. Each timestamp describes a half-open ms
/// interval. Carry fractional work forward without granting a whole ms
/// of extra time per sample. Derived metrics have no additional events.
struct SampleClock {
    earliest_ns: u128,
    latest_start_ns: u128,
    work_ns: u128,
}

impl SampleClock {
    const NS_PER_MS: u128 = 1_000_000;

    fn new(start_ms: u64) -> Self {
        Self {
            earliest_ns: u128::from(start_ms) * Self::NS_PER_MS,
            latest_start_ns: u128::MAX,
            work_ns: 0,
        }
    }

    fn observe(&mut self, emitted_ms: u64, duration_ms: f64) -> Result<(), LogError> {
        let reported = u128::from(emitted_ms) * Self::NS_PER_MS;
        let duration = (duration_ms * Self::NS_PER_MS as f64).round() as u128;
        let end = self.earliest_ns.saturating_add(duration);
        if end >= reported + Self::NS_PER_MS {
            return Err(LogError::Attempts);
        }
        self.earliest_ns = end.max(reported);
        self.work_ns += duration;
        // Emission happens before the module returns. Every prefix must
        // have started early enough to fit all work up to that timestamp.
        let latest = reported + Self::NS_PER_MS - 1 - self.work_ns;
        self.latest_start_ns = self.latest_start_ns.min(latest);
        Ok(())
    }

    fn fits(&self, duration_ms: f64) -> bool {
        let available = (duration_ms * Self::NS_PER_MS as f64).round() as u128;
        self.work_ns <= available
            && self.earliest_ns.saturating_sub(self.latest_start_ns) <= available
    }
}

fn projection_matches(expected: &ScoreEvent, actual: &ScoreEvent) -> bool {
    use crate::validate::score_value_matches as close;
    actual.provisional
        && expected.scoring_model == actual.scoring_model
        && expected.uncalibrated == actual.uncalibrated
        && close(expected.total, actual.total)
        && expected.categories.len() == actual.categories.len()
        && expected
            .categories
            .iter()
            .zip(&actual.categories)
            .all(|(a, b)| {
                a.key == b.key
                    && a.label == b.label
                    && close(Some(a.weight), Some(b.weight))
                    && close(Some(a.score), Some(b.score))
            })
}

/// A single sampler can interleave the sequential module lifecycle.
#[derive(Default)]
struct Attempts {
    stage: Stage,
    completed: usize,
    provisional: darcbench_scoring::ProvisionalScores,
    projections: usize,
    model: Option<darcbench_scoring::ScoringModel>,
    first_queue_ms: Option<u64>,
    ticks: usize,
    cpu_elapsed_ns: u64,
    cgroup_elapsed_usec: u64,
    preflight: Option<(u64, PreflightCompleted)>,
    samples: Vec<ModuleSampleEvent>,
    last_sample_seq: u64,
    interrupted_streams: Vec<InterruptedStream>,
    sample_limit: Option<usize>,
    sample_clock: Option<SampleClock>,
}

impl Attempts {
    fn observe(&mut self, bundle: &Bundle, event: &Envelope) -> Result<(), LogError> {
        use Event::*;
        if event.seq == 0 && !matches!(&event.event, RunCreated(_)) {
            return Err(LogError::Attempts);
        }
        // These are synchronous. The sampler and module workers start only
        // after admission, so no other event can occupy either position.
        if (event.seq == 1) != matches!(&event.event, PreflightStarted(_))
            || (event.seq == 2) != matches!(&event.event, PreflightCompleted(_))
        {
            return Err(LogError::Preflight);
        }
        let width = bundle.run.modules.len();
        let planned =
            |id: &darcbench_protocol::ModuleId| bundle.run.modules.iter().any(|m| &m.id == id);
        let completed = self.completed;
        let current = bundle.modules.get(completed);
        let positioned = |info: &darcbench_protocol::events::ModuleLifecycle| {
            width != 0
                && info.total as usize == width
                && info.index as usize == completed % width
                && info.module == bundle.run.modules[completed % width]
                && current.is_some_and(|r| {
                    r.module == info.module && r.cycle as usize == completed / width
                })
        };
        let window = current.and_then(|r| bundle.telemetry.cycle_windows.get(r.cycle as usize));
        let matches = match &event.event {
            RunCreated(info) => {
                event.seq == 0
                    && info.profile == bundle.run.profile
                    && info.modules == bundle.run.modules
                    && info.environment_digest == bundle.run.environment_digest
                    && info.agent_version == bundle.meta.agent_version
                    && info.scoring_model == bundle.scores.scoring_model
            }
            PreflightStarted(_) => true,
            PreflightCompleted(info) => {
                if info.passed {
                    if info.findings.iter().any(|finding| finding.blocking) {
                        return Err(LogError::Preflight);
                    }
                } else if bundle.run.state != RunState::Failed
                    || !bundle.modules.is_empty()
                    || !bundle.telemetry.cycle_windows.is_empty()
                    || bundle.telemetry.samples != 0
                {
                    return Err(LogError::Preflight);
                }
                self.preflight = Some((event.mono_ms, info.clone()));
                true
            }
            ModuleQueued(info)
            | ModulePreparing(info)
            | ModuleWarmup(info)
            | ModuleStarted(info) => {
                self.stage = match (&event.event, self.stage) {
                    (ModuleQueued(_), Stage::Idle) if info.phase.is_none() => {
                        self.first_queue_ms.get_or_insert(event.mono_ms);
                        // There is one sampler. It pushes each point before
                        // emitting its event and only then starts another.
                        if window.is_some_and(|w| w.start > self.ticks + 1) {
                            return Err(LogError::Telemetry);
                        }
                        Stage::Queued
                    }
                    (ModulePreparing(_), Stage::Queued)
                        if info.phase.as_deref() == Some("calibration") =>
                    {
                        Stage::Preparing
                    }
                    (ModuleWarmup(_), Stage::Preparing)
                        if info.phase.as_deref() == Some("warmup") =>
                    {
                        Stage::Warmup
                    }
                    (ModuleStarted(_), Stage::Warmup)
                        if info.phase.as_deref() == Some("measure") =>
                    {
                        self.sample_clock = current
                            .filter(|r| crate::evidence::stream::sequential(r))
                            .map(|_| SampleClock::new(event.mono_ms));
                        self.sample_limit = current.and_then(|r| {
                            stream::limit(
                                r,
                                bundle.run.workload_profile.unwrap_or(bundle.run.profile),
                            )
                        });
                        Stage::Measuring(event.mono_ms)
                    }
                    _ => return Err(LogError::Attempts),
                };
                positioned(info)
            }
            ModuleSample(sample) => {
                if !sample.duration_ms.is_finite() || sample.duration_ms < 0.0 {
                    return Err(LogError::Attempts);
                }
                if let Some(clock) = &mut self.sample_clock {
                    let setup = if current.is_some_and(|m| {
                        m.module.id.as_str() == "network.transfer"
                            && matches!(m.module.version.as_str(), "4.0.0" | "4.0.1")
                    }) {
                        // V4 waits before the timed window of every download
                        // group. The pause belongs to the module clock.
                        match sample.metric_key.as_str() {
                            "download.single" => 600.0,
                            "download.multi" => 2400.0,
                            _ => 0.0,
                        }
                    } else if sample.warmup && sample.rep == 0 {
                        stream::setup_floor_ms(
                            current.ok_or(LogError::Attempts)?,
                            sample,
                            bundle.run.workload_profile.unwrap_or(bundle.run.profile),
                        )
                        .ok_or(LogError::Attempts)?
                    } else {
                        0.0
                    };
                    clock.observe(event.mono_ms, sample.duration_ms + setup)?;
                }
                // A failed or cancelled attempt may still have streamed a
                // partial series. Keep that evidence inside its own attempt.
                if let Some(limit) = self.sample_limit {
                    if self.samples.len() >= limit {
                        return Err(LogError::Attempts);
                    }
                    self.samples.push(sample.clone());
                    self.last_sample_seq = event.seq;
                }
                matches!(self.stage, Stage::Measuring(_))
                    && current.is_some_and(|r| r.module.id == sample.module)
                    && sample.value.is_finite()
                    && sample.value >= 0.0
                    && (0.0..=1.0).contains(&sample.module_progress)
            }
            ModuleCompleted(_) | ModuleFailed(_) | ModuleCancelled(_) => {
                let (Stage::Measuring(start), Some(result)) = (self.stage, current) else {
                    return Err(LogError::Attempts);
                };
                if window.is_some_and(|w| w.end < self.ticks) {
                    return Err(LogError::Telemetry);
                }
                // The attempt starts after module.started and finishes before
                // this envelope. Both envelope clocks truncate to whole ms.
                let elapsed = event.mono_ms - start;
                if !(0.0..=elapsed as f64 + 1.0).contains(&result.duration_ms)
                    || self
                        .sample_clock
                        .take()
                        .is_some_and(|clock| !clock.fits(result.duration_ms))
                    || !stream::matches_attempt(
                        result,
                        bundle.run.workload_profile.unwrap_or(bundle.run.profile),
                        bundle.environment.cpu.logical_cpus,
                        &self.samples,
                    )
                {
                    return Err(LogError::Attempts);
                }
                let valid = match &event.event {
                    ModuleCompleted(info) => {
                        // Finalisation adds a fingerprint without changing measurements.
                        let mut expected = result.clone();
                        expected.context.remove(COMPARABILITY_CONTEXT_KEY);
                        matches!(
                            result.status,
                            ModuleStatus::Completed | ModuleStatus::Degraded
                        ) && info.result == expected
                    }
                    ModuleFailed(info) => {
                        result.module == info.module
                            && result.status == ModuleStatus::Failed
                            && result.error.as_ref() == Some(&info.error)
                            && (!info.fatal
                                || (completed + 1 == bundle.modules.len()
                                    && matches!(
                                        bundle.run.state,
                                        RunState::Failed | RunState::Cancelled
                                    )))
                    }
                    ModuleCancelled(info) => {
                        positioned(info)
                            && info.phase.is_none()
                            && result.status == ModuleStatus::Cancelled
                            && completed + 1 == bundle.modules.len()
                            && bundle.run.state == RunState::Cancelled
                    }
                    _ => false,
                };
                self.completed += 1;
                if let Some(minutes) = bundle.run.cycle_target_minutes {
                    if width != 0
                        && self.completed.is_multiple_of(width)
                        && (self.completed < bundle.modules.len()
                            || self.completed / width < bundle.telemetry.cycle_windows.len())
                        && !could_start_next_cycle(
                            minutes,
                            self.completed / width,
                            self.first_queue_ms.ok_or(LogError::Attempts)?,
                            event.mono_ms,
                        )
                    {
                        return Err(LogError::Attempts);
                    }
                }
                // Only a known schedule populates samples. Its checks above
                // bind every key to the producing revision. Never copy an
                // arbitrary metric label from an unknown or legacy stream.
                if valid && stream::interrupted(result) {
                    if let Some(last) = self.samples.last() {
                        let warmups = self.samples.iter().filter(|s| s.warmup).count();
                        self.interrupted_streams.push(InterruptedStream {
                            module: result.module.id.clone(),
                            cycle: result.cycle,
                            status: result.status,
                            warmup_events: warmups,
                            measured_events: self.samples.len() - warmups,
                            zero_values: self.samples.iter().filter(|s| s.value == 0.0).count(),
                            last_seq: self.last_sample_seq,
                            last_metric: last.metric_key.clone(),
                            last_rep: last.rep,
                            last_warmup: last.warmup,
                        });
                    }
                }
                self.samples.clear();
                self.stage = Stage::Idle;
                valid
            }
            ModuleTelemetry(tick) => {
                if tick.module.as_ref().is_some_and(|id| !planned(id)) {
                    return Err(LogError::Telemetry);
                }
                if let Some(interval) = tick.cpu_time {
                    let (setup, _) = self.preflight.as_ref().ok_or(LogError::Preflight)?;
                    self.cpu_elapsed_ns = self
                        .cpu_elapsed_ns
                        .checked_add(interval.elapsed_ns)
                        .ok_or(LogError::Telemetry)?;
                    // Process read midpoints delimit disjoint intervals.
                    // Missing observations never buy extra time.
                    if self.cpu_elapsed_ns / 1_000_000 > event.mono_ms - setup {
                        return Err(LogError::Telemetry);
                    }
                }
                if let Some(interval) = tick.cgroup_cpu {
                    let (setup, _) = self.preflight.as_ref().ok_or(LogError::Preflight)?;
                    self.cgroup_elapsed_usec = self
                        .cgroup_elapsed_usec
                        .checked_add(interval.elapsed_usec)
                        .ok_or(LogError::Telemetry)?;
                    // The first observation follows admission. Subsequent
                    // deltas are disjoint. Truncate only their sum so the
                    // envelope clocks can hide at most 999 microseconds.
                    if interval.elapsed_usec == 0
                        || self.cgroup_elapsed_usec / 1000 > event.mono_ms - setup
                        || bundle.telemetry.cgroup_cpu.is_none()
                    {
                        return Err(LogError::Telemetry);
                    }
                }
                self.ticks += 1;
                true
            }
            ModuleWarning(info) => planned(&info.module),
            Heartbeat(info) => info.state == RunState::Running && info.last_seq < event.seq,
            ScoreProvisional(actual) => {
                if !matches!(self.stage, Stage::Idle) {
                    return Err(LogError::Provisional);
                }
                if self.model.is_none() {
                    self.model =
                        darcbench_scoring::ScoringModel::for_version(&bundle.scores.scoring_model);
                }
                let expected = self
                    .provisional
                    .event(
                        self.model.as_ref().ok_or(LogError::Provisional)?,
                        bundle.run.profile,
                        bundle.modules.get(..completed).ok_or(LogError::Attempts)?,
                    )
                    .ok_or(LogError::Provisional)?;
                if !projection_matches(&expected, actual) {
                    return Err(LogError::Provisional);
                }
                self.projections += 1;
                true
            }
            ScoreFinal(_) => {
                let (setup, _) = self.preflight.as_ref().ok_or(LogError::Preflight)?;
                if let (RunState::Completed, Some(minutes)) =
                    (bundle.run.state, bundle.run.cycle_target_minutes)
                {
                    // This is an upper bound. Scratch setup, shutdown and
                    // scoring are also inside the two signed timestamps.
                    let cycles = completed.checked_div(width).ok_or(LogError::Attempts)?;
                    if !crate::evidence::completed_at_write_allowance(&bundle.run)
                        && !crate::evidence::could_finish_endurance(
                            minutes,
                            cycles,
                            event.mono_ms - setup,
                        )
                    {
                        return Err(LogError::Attempts);
                    }
                }
                event.seq.checked_add(1) == Some(bundle.run.event_count)
                    && event.mono_ms <= bundle.run.duration_ms
            }
            RunCompleted(_) | ReportGenerated(_) | RunInvalidated(_) => false,
        };
        matches.then_some(()).ok_or(LogError::Attempts)
    }

    fn finish(&self, bundle: &Bundle) -> Result<(), LogError> {
        if !crate::evidence::cycle_count_matches(bundle) {
            return Err(LogError::Telemetry);
        }
        if !matches!(self.stage, Stage::Idle) || self.completed != bundle.modules.len() {
            return Err(LogError::Attempts);
        }
        let (_, preflight) = self.preflight.as_ref().ok_or(LogError::Preflight)?;
        // V1 allows streams without live projections. A partial sequence
        // cannot count as a faithful record of the live calculation.
        if self.projections != 0
            && self.projections
                != bundle
                    .modules
                    .iter()
                    .filter(|m| {
                        matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
                    })
                    .count()
        {
            return Err(LogError::Provisional);
        }
        check_disclosed_resources(bundle, preflight)?;
        check_storage_budget(bundle, preflight)
    }
}

/// The cycle clock starts no later than the first queue. The forecast
/// runs after the last terminal attempt and before the next queue. Every
/// event clock floors to whole milliseconds. Use the shortest possible
/// interval in integer nanoseconds and the same integer division as the
/// producer. A delay after admission cannot invalidate an earlier forecast.
fn could_start_next_cycle(minutes: u32, cycles: usize, first_ms: u64, end_ms: u64) -> bool {
    if cycles < 2 {
        return true;
    }
    let gap = u128::from(end_ms.saturating_sub(first_ms));
    let lower_ns = (gap * 1_000_000).saturating_sub(999_999);
    lower_ns + lower_ns / cycles as u128 <= u128::from(minutes) * 60_000_000_000
}

/// The signed prefix is the only place to check the operator's resource
/// preview. This is a lower bound for memory, since other workloads,
/// evidence and the results filesystem can increase the run peak.
fn check_disclosed_resources(
    bundle: &Bundle,
    preflight: &PreflightCompleted,
) -> Result<(), LogError> {
    crate::evidence::check_reservation(bundle, Some(preflight)).map_err(|_| LogError::Preflight)?;
    for m in &bundle.modules {
        if m.module.id.as_str() == "memory.bandwidth"
            && KernelContract::of(&m.module).is_some()
            && matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
        {
            let peak = m
                .context
                .get("plan")
                .and_then(|p| p.get("peak_alloc_bytes"))
                .and_then(|v| v.as_u64())
                .ok_or(LogError::Preflight)?;
            if peak == 0 || peak > preflight.estimated_peak_memory_bytes {
                return Err(LogError::Preflight);
            }
        }
    }
    // Network v4 is the only external workload in this catalogue. Charge
    // the full allowance in the preview even if no body was downloaded.
    if preflight.passed
        && bundle.run.modules.iter().any(|m| {
            m.id.as_str() == "network.transfer" && matches!(m.version.as_str(), "4.0.0" | "4.0.1")
        })
        && (preflight.estimated_network_bytes != 512 << 20
            || !one_warning(preflight, "network.egress"))
    {
        return Err(LogError::Preflight);
    }
    Ok(())
}

fn one_warning(preflight: &PreflightCompleted, check: &str) -> bool {
    let mut notices = preflight.findings.iter().filter(|f| f.check == check);
    notices
        .next()
        .is_some_and(|f| f.severity == darcbench_protocol::events::Severity::Warning && !f.blocking)
        && notices.next().is_none()
}

/// A passed preflight discloses the footprint once and logical writes
/// across all projected passes, even if an attempt never starts. A bundle
/// alone lacks this prefix.
fn check_storage_budget(bundle: &Bundle, preflight: &PreflightCompleted) -> Result<(), LogError> {
    let run = &bundle.run;
    if !preflight.passed {
        return Ok(());
    }
    let Some(storage) = run.modules.iter().find(|m| {
        m.id.as_str() == "storage.mixed"
            && matches!(
                m.version.as_str(),
                "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0"
            )
    }) else {
        return Ok(());
    };
    if !one_warning(preflight, "storage.wear") {
        return Err(LogError::StorageBudget);
    }
    let profile = run.workload_profile.unwrap_or(run.profile);
    let footprint = preflight.estimated_bytes_written;
    let rewrites = crate::evidence::storage_rewrites(profile);
    let reserve = footprint
        .checked_add(rewrites)
        .ok_or(LogError::StorageBudget)?;
    let mut remaining = preflight.estimated_write_volume_bytes;
    if profile != Profile::Endurance {
        return check_single_storage_pass(bundle, footprint, reserve, remaining);
    }
    // Storage v3 is the sole writer in the Endurance catalogue.
    let windows = &bundle.telemetry.cycle_windows;
    let fixture = footprint;
    if !crate::evidence::valid_storage_fixture(fixture) {
        return Err(LogError::StorageBudget);
    }

    // Five 120 MiB shares in each of eight phases. A forecast pays for
    // at least two passes. Only replay time estimates for known versions.
    if !remaining.is_multiple_of(reserve) || remaining / reserve < 2 {
        return Err(LogError::StorageBudget);
    }
    let pass_seconds = run.modules.iter().try_fold(0_u64, |total, m| {
        let seconds = match (m.id.as_str(), m.version.as_str()) {
            // Each shape budgets eight 200 ms phases. Memory adds a
            // second per shape, storage adds fixture fill at 600 MiB/s.
            ("cpu.mixed", _) if KernelContract::of(m).is_some() => 16,
            ("memory.bandwidth", _) if KernelContract::of(m).is_some() => 34,
            ("storage.mixed", "3.0.0" | "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0") => {
                13 + (fixture >> 20).div_ceil(600)
            }
            _ => return None,
        };
        total.checked_add(seconds)
    });
    if let Some(seconds) = pass_seconds {
        let minutes = run.cycle_target_minutes.ok_or(LogError::StorageBudget)?;
        let projected = (u64::from(minutes) * 60 / seconds).max(2);
        if remaining / reserve != projected
            || seconds.checked_mul(projected) != Some(preflight.estimated_duration_s)
        {
            return Err(LogError::StorageBudget);
        }
    }

    // The runner reserves before opening the window, even if interrupted
    // before the first module. Never loop over an unchecked cycle number.
    let mut attempts = bundle
        .modules
        .iter()
        .filter(|m| m.module.id == storage.id)
        .peekable();
    for window in windows {
        remaining = remaining
            .checked_sub(reserve)
            .ok_or(LogError::StorageBudget)?;
        let Some(m) = attempts.next_if(|m| m.cycle == window.cycle) else {
            continue;
        };
        if !matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded) {
            continue;
        }
        if m.context
            .get("plan")
            .and_then(|p| p.get("fixture_bytes"))
            .and_then(|v| v.as_u64())
            != Some(fixture)
        {
            return Err(LogError::StorageBudget);
        }
        // Missing or inconsistent counters earn no refund. The independent
        // metric contract also checks the figures against the actual work.
        let counter = |key: &str| m.context.get(key).and_then(|v| v.as_u64());
        if counter("logical_write_limit_bytes") == Some(reserve) {
            if let Some(spent) =
                counter("logical_write_bytes").filter(|n| (1..=reserve).contains(n))
            {
                remaining += reserve - spent;
            }
        }
    }
    if attempts.next().is_some() {
        return Err(LogError::StorageBudget);
    }
    // The runner stops only when it cannot reserve another pass. Anything
    // else that ends early did not complete.
    if crate::evidence::completed_at_write_allowance(run) && remaining >= reserve {
        return Err(LogError::StorageBudget);
    }
    Ok(())
}

fn check_single_storage_pass(
    bundle: &Bundle,
    footprint: u64,
    reserve: u64,
    volume: u64,
) -> Result<(), LogError> {
    // Other writers reserve at least their footprint. For a mixed
    // selection the total does not reveal the fixture in isolation.
    let sole_writer = bundle.run.modules.iter().all(|m| {
        matches!(
            m.id.as_str(),
            "storage.mixed" | "cpu.mixed" | "memory.bandwidth" | "web.static" | "network.transfer"
        )
    });
    if volume < reserve
        || footprint < crate::evidence::MIN_STORAGE_FIXTURE
        || (sole_writer
            && (volume != reserve || !crate::evidence::valid_storage_fixture(footprint)))
    {
        return Err(LogError::StorageBudget);
    }
    for m in bundle.modules.iter().filter(|m| {
        m.module.id.as_str() == "storage.mixed"
            && matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
    }) {
        let fixture = m
            .context
            .get("plan")
            .and_then(|p| p.get("fixture_bytes"))
            .and_then(|v| v.as_u64())
            .ok_or(LogError::StorageBudget)?;
        if !crate::evidence::valid_storage_fixture(fixture)
            || fixture > footprint
            || (sole_writer && fixture != footprint)
        {
            return Err(LogError::StorageBudget);
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::evidence::io_tests::endurance_bundle;
    use darcbench_protocol::events::{
        ModuleCompletedEvent, ModuleFailedEvent, ModuleLifecycle, PreflightCompleted,
        PreflightFinding, ReportGenerated, RiskClass, RunCreated, Severity,
    };
    use darcbench_scoring::ScoringModel;

    fn rss_tick(agent_rss_bytes: Option<u64>) -> Event {
        let sample = TelemetrySnapshot {
            agent_rss_bytes,
            ..Default::default()
        };
        Event::ModuleTelemetry(
            serde_json::from_value(serde_json::to_value(sample).unwrap()).unwrap(),
        )
    }

    #[test]
    fn agent_rss_single_tick_and_unreadable_cycle_keep_their_boundaries() {
        use crate::bundle::AgentRss;

        let mut b = endurance_bundle(2);
        b.telemetry.cycle_windows[0].end = 1;
        b.telemetry.cycle_windows[1].start = 1;
        b.telemetry.cycle_windows[1].end = 3;
        let (mut b, log) = signed_stream(b, &[preflight()], |events| {
            events.insert(7, (0, rss_tick(Some(8192))));
            let last = events
                .iter()
                .rposition(|(_, event)| matches!(event, Event::ModuleStarted(_)))
                .unwrap();
            let ms = events[last].0;
            events.splice(
                last + 1..last + 1,
                [(ms, rss_tick(None)), (ms, rss_tick(None))],
            );
        });
        let single = AgentRss {
            samples: 1,
            min_bytes: 8192,
            max_bytes: 8192,
            first_bytes: Some(8192),
            last_bytes: Some(8192),
        };
        let checked = verify_reader(&b, log.as_bytes()).unwrap();
        assert_eq!(
            checked.agent_rss_by_cycle,
            [
                CycleRss {
                    cycle: 0,
                    ticks: 1,
                    observed: Some(single)
                },
                CycleRss {
                    cycle: 1,
                    ticks: 2,
                    observed: None
                },
            ]
        );
        let whole_run = AgentRss {
            last_bytes: None,
            ..single
        };
        assert_eq!(b.telemetry.agent_rss, Some(whole_run));
        // Even without a log, three observations cannot fit when the last
        // tick is missing, nor can one reading cover two different ticks.
        for impossible in [
            AgentRss {
                samples: 3,
                ..whole_run
            },
            single,
        ] {
            b.telemetry.agent_rss = Some(impossible);
            assert!(!b.telemetry_consistent());
        }
    }

    #[test]
    fn a_saved_review_checks_discarded_ticks_and_keeps_the_peak_before_the_chart() {
        let mut b = endurance_bundle(2);
        let total = 201;
        b.telemetry.cycle_windows[0].end = total;
        b.telemetry.cycle_windows[1].start = total;
        b.telemetry.cycle_windows[1].end = total;
        let (b, raw) = signed_stream(b, &[preflight()], |events| {
            events.splice(
                7..7,
                (0..total).map(|i| {
                    (
                        0,
                        rss_tick(match i {
                            0 => Some(8192),
                            1 => None,
                            _ => Some(1024),
                        }),
                    )
                }),
            );
        });
        let bundle = crate::AuthenticatedBundle::try_from(b).unwrap();
        let tail = bundle.recording_tail(raw.as_bytes()).unwrap();
        assert_eq!(
            tail.summary,
            verify_reader(&bundle, raw.as_bytes()).unwrap()
        );
        assert_eq!(tail.telemetry.len(), 180);
        assert_eq!(tail.agent_rss_peak, Some(8192));
        assert!(tail.agent_rss_missing);
        let (verified, series) = bundle.recording_timeline(raw.as_bytes()).unwrap();
        assert_eq!(verified, tail.summary);
        assert_eq!(series, tail.timeline);
        let series = series.unwrap();
        assert_eq!(series.ticks, total);
        assert!(serde_json::to_value(&series)
            .unwrap()
            .get("external_cpu")
            .is_none());
        let threshold = Some("2.5".parse().unwrap());
        let (filtered, detail) = bundle
            .recording_timeline_with_external_cpu(raw.as_bytes(), threshold)
            .unwrap();
        assert_eq!(verified, filtered);
        let mut detail = detail.unwrap();
        let activity = detail.external_cpu.take().unwrap();
        assert_eq!(activity.above_pct, 2.5);
        assert_eq!(detail, series);
        let first = series.windows.iter().find(|w| w.ticks > 0).unwrap();
        assert_eq!(first.ticks, total);
        let rss = first.agent_rss_mib.unwrap();
        assert_eq!(rss.n, total - 1);
        assert_eq!(rss.max, 8. / 1024.);
        assert_eq!(rss.min, 1. / 1024.);
        assert_eq!(first.first_cycle, Some(0));
        assert_eq!(first.last_cycle, Some(0));
        assert_eq!(first.cycle_ticks, total);
        assert_eq!(tail.preflight, Some(preflight()));
        assert!(tail
            .milestones
            .iter()
            .all(|m| !matches!(m.event, Event::ModuleTelemetry(_) | Event::ModuleSample(_))));
        let altered = raw.replacen(r#""agent_rss_bytes":8192"#, r#""agent_rss_bytes":4096"#, 1);
        assert_ne!(altered, raw);
        assert!(matches!(
            bundle.recording_timeline(altered.as_bytes()),
            Err(LogError::Digest)
        ));
        assert!(matches!(
            bundle.recording_timeline_with_external_cpu(altered.as_bytes(), threshold),
            Err(LogError::Digest)
        ));
        assert!(matches!(
            bundle.recording_tail(altered.as_bytes()),
            Err(LogError::Digest)
        ));
    }

    #[test]
    fn agent_rss_coverage_is_recomputed_from_the_signed_ticks() {
        let stream = |rss: [Option<u64>; 3]| {
            let mut b = endurance_bundle(2);
            b.telemetry.cycle_windows[0].end = 3;
            b.telemetry.cycle_windows[1].start = 3;
            b.telemetry.cycle_windows[1].end = 3;
            make_signed_stream(b, &[preflight()], |events| {
                events.splice(7..7, rss.map(|value| (0, rss_tick(value))));
            })
        };
        let (mut b, log) = stream([None, Some(8192), Some(4096)]);
        assert!(verify(&b, &log).unwrap().telemetry_recomputed);
        let checked = verify_reader(&b, log.as_bytes()).unwrap();
        assert_eq!(
            checked.agent_rss_by_cycle,
            vec![
                CycleRss {
                    cycle: 0,
                    ticks: 3,
                    observed: b.telemetry.agent_rss
                },
                CycleRss {
                    cycle: 1,
                    ticks: 0,
                    observed: None
                },
            ]
        );
        let measured = b.telemetry.agent_rss.as_mut().unwrap();
        assert_eq!(measured.samples, 2);
        assert_eq!(measured.first_bytes, None);
        assert_eq!(measured.last_bytes, Some(4096));
        measured.max_bytes = 16384;
        // Keep both the signature and the terminal report descriptor valid
        // to isolate the discrepancy in the telemetry summary.
        let check_changed = |candidate: &mut Bundle| {
            candidate
                .sign(&crate::AgentKey::generate().unwrap())
                .unwrap();
            let mut lines: Vec<_> = log.lines().map(str::to_owned).collect();
            let line = &mut lines[candidate.run.event_count as usize];
            let mut envelope: Envelope = serde_json::from_str(line).unwrap();
            let Event::ReportGenerated(report) = &mut envelope.event else {
                unreachable!()
            };
            report.bundle_sha256 = candidate.digest().unwrap();
            report.bytes = serde_json::to_vec_pretty(&candidate).unwrap().len() as u64;
            *line = serde_json::to_string(&envelope).unwrap();
            assert!(matches!(
                verify(candidate, &lines.join("\n")),
                Err(LogError::Telemetry)
            ));
        };
        check_changed(&mut b);
        b.telemetry.agent_rss = None;
        check_changed(&mut b);
        for invalid in [0, 4097] {
            let (bad, events) = stream([Some(1024), Some(invalid), Some(8192)]);
            assert!(matches!(verify(&bad, &events), Err(LogError::Telemetry)));
        }
        let (old, events) = stream([None, None, None]);
        assert!(!serde_json::to_value(&old.telemetry)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("agent_rss"));
        assert!(verify_reader(&old, events.as_bytes())
            .unwrap()
            .agent_rss_by_cycle
            .is_empty());
    }

    #[test]
    fn signed_replay_distinguishes_missing_procfs_fields_from_observed_zeroes() {
        use darcbench_protocol::events::ProcfsReadings;
        let zero = TelemetrySnapshot {
            procfs: Some(ProcfsReadings {
                load1: true,
                memory: true,
                swap: true,
            }),
            mem_total_bytes: 1024,
            ..Default::default()
        };
        let missing = TelemetrySnapshot {
            procfs: Some(ProcfsReadings::default()),
            ..Default::default()
        };
        let replay = |second: TelemetrySnapshot| {
            let mut b = endurance_bundle(2);
            b.telemetry.cycle_windows[0].end = 2;
            b.telemetry.cycle_windows[1].start = 2;
            b.telemetry.cycle_windows[1].end = 2;
            signed_replay_with(b, &[preflight()], |events| {
                events.splice(
                    7..7,
                    [zero.clone(), second].into_iter().map(|sample| {
                        (
                            0,
                            Event::ModuleTelemetry(
                                serde_json::from_value(serde_json::to_value(sample).unwrap())
                                    .unwrap(),
                            ),
                        )
                    }),
                );
            })
            .map(|_| ())
        };
        replay(missing.clone()).unwrap();
        replay(zero.clone()).unwrap();
        for invalid in [
            TelemetrySnapshot::default(),
            TelemetrySnapshot {
                load1: 0.1,
                ..missing.clone()
            },
            TelemetrySnapshot {
                load1: -0.1,
                ..zero.clone()
            },
            TelemetrySnapshot {
                mem_total_bytes: 1024,
                ..missing.clone()
            },
            TelemetrySnapshot {
                mem_total_bytes: 0,
                ..zero.clone()
            },
            TelemetrySnapshot {
                swap_used_bytes: 1,
                ..missing.clone()
            },
        ] {
            assert_eq!(replay(invalid), Err(LogError::Telemetry));
        }
    }

    #[test]
    fn a_consistent_mean_cannot_hide_an_impossible_cpu_reading() {
        let replay = |busy, residual, steal| {
            let mut b = endurance_bundle(2);
            b.telemetry.cycle_windows[0].end = 2;
            b.telemetry.cycle_windows[1].start = 2;
            b.telemetry.cycle_windows[1].end = 2;
            signed_replay_with(b, &[preflight()], |events| {
                let tick = |busy, residual, steal| {
                    let sample = TelemetrySnapshot {
                        cpu_busy_pct: busy,
                        cpu_external_busy_pct: residual,
                        cpu_steal_pct: steal,
                        ..Default::default()
                    };
                    (
                        0,
                        Event::ModuleTelemetry(
                            serde_json::from_value(serde_json::to_value(sample).unwrap()).unwrap(),
                        ),
                    )
                };
                events.splice(7..7, [tick(busy, residual, steal), tick(20.0, 0.0, 0.0)]);
            })
            .map(|_| ())
        };
        replay(80.0, 80.0, 20.0).unwrap();
        assert_eq!(replay(80.0, 80.0, 30.0), Err(LogError::Telemetry));
        assert_eq!(replay(80.0, 90.0, 20.0), Err(LogError::Telemetry));
    }

    #[test]
    fn core_only_signed_replay_binds_source_count_and_alarms() {
        let replay = |declarations, channels, alarm| {
            let mut bundle = endurance_bundle(2);
            bundle.environment.cpu.physical_cores = Some(12);
            bundle.run.environment_digest = bundle.environment.performance_digest();
            bundle.telemetry.cycle_windows[0].end = 1;
            bundle.telemetry.cycle_windows[1].start = 1;
            bundle.telemetry.cycle_windows[1].end = 1;
            let mut check = preflight();
            for _ in 0..declarations {
                check.findings.push(PreflightFinding {
                    check: "cpu.core_channels".into(),
                    severity: Severity::Info,
                    blocking: false,
                    message: "Core-only coverage".into(),
                });
            }
            let (bundle, raw) = make_signed_stream(bundle, &[check], |events| {
                let sample = TelemetrySnapshot {
                    cpu_temp_c: Some(50.0),
                    cpu_critical_margin_c: Some(46.0),
                    cpu_core_coverage: Some(darcbench_protocol::events::CoreCoverage {
                        channels,
                        alarm,
                        at_max: false,
                    }),
                    ..Default::default()
                };
                let tick = serde_json::from_value(serde_json::to_value(sample).unwrap()).unwrap();
                events.insert(7, (0, Event::ModuleTelemetry(tick)));
            });
            let outcome = crate::verify_offline(&bundle);
            assert_eq!(outcome.signature_valid, Some(true));
            if alarm || channels != 12 {
                // These inconsistencies are now visible even without the event stream.
                assert_eq!(outcome.recomputation_matched, Some(false));
                assert_eq!(outcome.mismatch_field.as_deref(), Some("telemetry"));
            } else {
                // A missing or duplicate declaration is an event-only error.
                assert_eq!(outcome.recomputation_matched, Some(true));
            }
            let replay = verify(&bundle, &raw).map(|_| ());
            let reader = std::io::BufReader::with_capacity(113, raw.as_bytes());
            assert_eq!(verify_reader(&bundle, reader).map(|_| ()), replay);
            replay
        };
        replay(1, 12, false).unwrap();
        assert_eq!(replay(2, 12, false), Err(LogError::Telemetry));
        assert_eq!(replay(0, 12, false), Err(LogError::Telemetry));
        assert_eq!(replay(1, 11, false), Err(LogError::Telemetry));
        assert_eq!(replay(1, 12, true), Err(LogError::Telemetry));
    }

    #[test]
    fn core_only_alarm_cannot_be_replayed_as_a_completed_run() {
        let mut sample = TelemetrySnapshot {
            cpu_temp_c: Some(48.0),
            cpu_critical_margin_c: Some(48.0),
            cpu_core_coverage: Some(darcbench_protocol::events::CoreCoverage {
                channels: 12,
                ..Default::default()
            }),
            ..Default::default()
        };
        let samples = std::slice::from_ref(&sample);
        assert!(thermal_stop_consistent(samples, RunState::Completed));
        sample.cpu_core_coverage.as_mut().unwrap().alarm = true;
        let samples = std::slice::from_ref(&sample);
        assert!(thermal_stop_consistent(samples, RunState::Cancelled));
        assert!(!thermal_stop_consistent(samples, RunState::Completed));
        assert!(!thermal_stop_consistent(
            &[sample.clone(), sample],
            RunState::Cancelled
        ));
    }

    #[test]
    fn the_thermal_stop_is_the_last_watchdog_observation() {
        let replay = |state, margins: &[Option<f64>], temps: &[f64]| {
            let mut b = endurance_bundle(2);
            b.run.state = state;
            b.telemetry.cycle_windows[0].end = temps.len();
            b.telemetry.cycle_windows[1].start = temps.len();
            b.telemetry.cycle_windows[1].end = temps.len();
            signed_replay_with(b, &[preflight()], |events| {
                let ticks = temps.iter().enumerate().map(|(i, &temp)| {
                    let sample = TelemetrySnapshot {
                        cpu_temp_c: Some(temp),
                        cpu_critical_margin_c: margins.get(i).copied().flatten(),
                        ..Default::default()
                    };
                    let tick =
                        serde_json::from_value(serde_json::to_value(sample).unwrap()).unwrap();
                    (0, Event::ModuleTelemetry(tick))
                });
                events.splice(7..7, ticks);
            })
            .map(|_| ())
        };
        use RunState::{Cancelled, Completed};
        replay(Completed, &[Some(0.1)], &[95.0]).unwrap();
        replay(Cancelled, &[Some(0.0)], &[95.0]).unwrap();
        // A completed run at zero margin already fails offline verification
        // of the summary, before replay. Check the independent tick rule too.
        assert!(!thermal_stop_consistent(
            &[TelemetrySnapshot {
                cpu_temp_c: Some(95.0),
                cpu_critical_margin_c: Some(0.0),
                ..Default::default()
            }],
            Completed
        ));
        assert_eq!(
            replay(Cancelled, &[Some(-0.1)], &[95.0, 75.0]),
            Err(LogError::Telemetry)
        );
        replay(Completed, &[], &[100.0; 29]).unwrap();
        let mut interrupted = [100.0; 31];
        interrupted[1] = 99.9;
        replay(Completed, &[], &interrupted).unwrap();
        replay(Cancelled, &[], &[100.0; 30]).unwrap();
        assert_eq!(
            replay(Completed, &[], &[100.0; 30]),
            Err(LogError::Telemetry)
        );
        assert_eq!(
            replay(Cancelled, &[], &[100.0; 31]),
            Err(LogError::Telemetry)
        );
    }

    #[test]
    fn counter_placeholders_and_rounding_respect_the_available_capacity() {
        let valid = |tick| valid_counter_intervals(&[tick]);
        let mut sample = TelemetrySnapshot {
            cpu_busy_pct: 100.0 / 3.0,
            cpu_steal_pct: 100.0 / 3.0,
            cpu_iowait_pct: 100.0 / 3.0,
            ..Default::default()
        };
        assert!(valid(sample.clone()));
        sample.cpu_unavailable = true;
        assert!(!valid(sample));
        for value in [-0.1, 100.1, f64::NAN, f64::INFINITY] {
            assert!(!valid(TelemetrySnapshot {
                cpu_busy_pct: value,
                ..Default::default()
            }));
        }
        assert!(!valid(TelemetrySnapshot {
            cpu_busy_pct: 10.0,
            cpu_external_busy_pct: 1.0,
            cpu_external_unavailable: true,
            ..Default::default()
        }));
        assert!(!valid(TelemetrySnapshot {
            mem_total_bytes: 1024,
            mem_used_bytes: 1025,
            ..Default::default()
        }));
    }

    fn timed_tick() -> TelemetrySnapshot {
        TelemetrySnapshot {
            cpu_busy_pct: 60.0,
            cpu_steal_pct: 10.0,
            cpu_iowait_pct: 20.0,
            cpu_external_busy_pct: 7.0,
            cpu_interval_ticks: Some(1),
            cpu_time: Some(darcbench_protocol::events::CpuTimeInterval {
                total_ticks: 150,
                busy_ticks: 90,
                steal_ticks: 15,
                iowait_ticks: 30,
                process_ticks: 106,
                online_cpus: 2,
                ticks_per_second: 100,
                elapsed_ns: 1_000_000_000,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn typed_observation_matches_the_flat_wire_including_legacy_defaults() {
        use darcbench_protocol::events::{CgroupCpuInterval, CoreCoverage, ProcfsReadings};

        let mut rich = timed_tick();
        rich.cpu_critical_margin_partial = true;
        rich.cpu_critical_margin_c = Some(2.0);
        rich.cpu_core_coverage = Some(CoreCoverage {
            channels: 4,
            alarm: true,
            at_max: false,
        });
        rich.cpu_temp_c = Some(71.0);
        rich.cpu_freq_mhz = Some(1500.0);
        rich.agent_rss_bytes = Some(65536);
        rich.procfs = Some(ProcfsReadings {
            memory: true,
            load1: true,
            swap: true,
        });
        rich.load1 = -0.0;
        rich.mem_total_bytes = u64::MAX;
        rich.mem_used_bytes = (1 << 54) + 1;
        rich.swap_used_bytes = 4096;
        rich.cgroup_cpu = Some(CgroupCpuInterval {
            elapsed_usec: 99,
            usage_usec: 33,
            periods: Some(12),
            throttled_periods: Some(3),
            throttled_usec: None,
        });
        rich.psi_cpu_some_avg10 = Some(7.75);
        rich.psi_mem_some_avg10 = Some(1.125);
        rich.psi_io_some_avg10 = Some(2.875);
        rich.disk_read_bytes_per_s = 18;
        rich.disk_write_bytes_per_s = 22;
        rich.net_rx_bytes_per_s = 93;
        rich.net_tx_bytes_per_s = 74;
        let missing = TelemetrySnapshot {
            cpu_unavailable: true,
            cpu_external_unavailable: true,
            net_unavailable: true,
            disk_unavailable: true,
            ..Default::default()
        };
        let mut legacy = serde_json::to_value(TelemetrySnapshot::default()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .retain(|k, v| !v.is_null() && !v.is_boolean() && k != "cpu_external_busy_pct");
        let mut current = serde_json::to_value(rich).unwrap();
        current["module"] = "cpu.mixed".into();
        current["future_field"] = serde_json::json!({"version": 2});
        for mut value in [current, legacy, serde_json::to_value(missing).unwrap()] {
            value["type"] = "module.telemetry".into();
            let line = serde_json::to_vec(&value).unwrap();
            let by_wire: TelemetrySnapshot = serde_json::from_slice(&line).unwrap();
            let event = serde_json::from_value(crate::input::event_value(&line).unwrap()).unwrap();
            let Event::ModuleTelemetry(body) = event else {
                panic!("wrong event")
            };
            let projection = TelemetrySnapshot::from(body.as_ref());
            assert_eq!(
                serde_json::to_vec(&projection).unwrap(),
                serde_json::to_vec(&by_wire).unwrap()
            );
        }
    }

    #[test]
    fn missing_residuals_do_not_choose_or_reset_the_clock_mode() {
        let missing = TelemetrySnapshot {
            cpu_external_unavailable: true,
            ..Default::default()
        };
        let legacy = TelemetrySnapshot::default();
        assert!(valid_counter_intervals(&[
            missing.clone(),
            timed_tick(),
            missing.clone()
        ]));
        assert!(valid_counter_intervals(&[
            missing.clone(),
            legacy.clone(),
            missing.clone()
        ]));
        for (first, last) in [(legacy.clone(), timed_tick()), (timed_tick(), legacy)] {
            assert!(!valid_counter_intervals(&[
                missing.clone(),
                first,
                missing.clone(),
                last
            ]));
        }
    }

    #[test]
    fn cpu_time_explains_each_rate_and_covers_every_available_residual() {
        assert!(valid_counter_intervals(&[timed_tick()]));
        let mut clamped = timed_tick();
        clamped.cpu_external_busy_pct = 0.0;
        clamped.cpu_time.as_mut().unwrap().process_ticks = 300;
        assert!(valid_counter_intervals(&[clamped]));
        for field in [
            "total_ticks",
            "busy_ticks",
            "steal_ticks",
            "iowait_ticks",
            "process_ticks",
            "online_cpus",
            "ticks_per_second",
            "elapsed_ns",
        ] {
            for bad in [0, 1, u32::MAX] {
                let mut value = serde_json::to_value(timed_tick()).unwrap();
                value["cpu_time"][field] = bad.into();
                let tick = serde_json::from_value(value).unwrap();
                assert!(!valid_counter_intervals(&[tick]), "{field} = {bad}");
            }
        }
        let mut old = timed_tick();
        old.cpu_time = None;
        assert!(valid_counter_intervals(&[old.clone()]));
        assert!(!valid_counter_intervals(&[old.clone(), timed_tick()]));
        old.cpu_external_busy_pct = 0.0;
        old.cpu_external_unavailable = true;
        assert!(valid_counter_intervals(&[timed_tick(), old.clone()]));
        old.cpu_time = timed_tick().cpu_time;
        assert!(!valid_counter_intervals(&[old]));
        let mut missing_span = timed_tick();
        missing_span.cpu_interval_ticks = None;
        assert!(!valid_counter_intervals(&[missing_span]));
        let mut changed_hz = timed_tick();
        let interval = changed_hz.cpu_time.as_mut().unwrap();
        interval.ticks_per_second *= 2;
        interval.process_ticks *= 2;
        assert!(!valid_counter_intervals(&[timed_tick(), changed_hz]));
    }

    #[test]
    fn cpu_time_fits_the_signed_clock_and_a_recomputed_summary_cannot_mask_wrong_rates() {
        let replay = |elapsed_ns, residual| {
            let mut b = endurance_bundle(2);
            b.telemetry.cycle_windows[0].end = 2;
            b.telemetry.cycle_windows[1].start = 2;
            b.telemetry.cycle_windows[1].end = 2;
            signed_replay_with(b, &[preflight()], |events| {
                let tick = |elapsed_ns| {
                    let mut sample = timed_tick();
                    let interval = sample.cpu_time.as_mut().unwrap();
                    interval.elapsed_ns = elapsed_ns;
                    interval.process_ticks = 0;
                    sample.cpu_external_busy_pct = residual;
                    let value = serde_json::to_value(sample).unwrap();
                    (
                        0,
                        Event::ModuleTelemetry(serde_json::from_value(value).unwrap()),
                    )
                };
                events.splice(7..7, [tick(400_000), tick(elapsed_ns)]);
            })
            .map(|_| ())
        };
        replay(599_999, 60.0).unwrap();
        assert_eq!(replay(600_000, 60.0), Err(LogError::Telemetry));
        assert_eq!(replay(599_999, 59.0), Err(LogError::Telemetry));
        assert_eq!(replay(u64::MAX, 60.0), Err(LogError::Telemetry));
    }

    #[test]
    fn cgroup_observation_time_must_fit_before_emission_even_with_parallel_cpu_work() {
        let replay = |first, second| {
            let mut b = endurance_bundle(2);
            b.telemetry.cycle_windows[0].end = 2;
            b.telemetry.cycle_windows[1].start = 2;
            b.telemetry.cycle_windows[1].end = 2;
            signed_replay_with(b, &[preflight()], |events| {
                let tick = |elapsed_usec| {
                    let sample = TelemetrySnapshot {
                        cgroup_cpu: Some(darcbench_protocol::events::CgroupCpuInterval {
                            elapsed_usec,
                            usage_usec: 4000,
                            periods: None,
                            throttled_periods: None,
                            throttled_usec: Some(3000),
                        }),
                        ..Default::default()
                    };
                    (
                        0,
                        Event::ModuleTelemetry(
                            serde_json::from_value(serde_json::to_value(sample).unwrap()).unwrap(),
                        ),
                    )
                };
                events.splice(7..7, [tick(first), tick(second)]);
            })
            .map(|_| ())
        };
        replay(400, 599).unwrap();
        assert_eq!(replay(400, 600), Err(LogError::Telemetry));
        // The total alone can cover two positive intervals. Only the
        // original log exposes the individual zero-length observation.
        assert_eq!(replay(0, 2), Err(LogError::Telemetry));
    }

    #[test]
    fn unavailable_io_fields_cannot_claim_traffic() {
        let mut tick = TelemetrySnapshot {
            disk_unavailable: true,
            net_unavailable: true,
            ..Default::default()
        };
        for (disk, network, valid) in [(0, 0, true), (1, 0, false), (0, 1, false)] {
            tick.disk_write_bytes_per_s = disk;
            tick.net_rx_bytes_per_s = network;
            assert_eq!(valid_counter_intervals(std::slice::from_ref(&tick)), valid);
        }
        tick.net_unavailable = false;
        assert!(valid_counter_intervals(&[tick]));
    }

    #[test]
    fn cpu_ticks_must_fit_between_recorded_counter_reads() {
        let tick = |span, unavailable| TelemetrySnapshot {
            cpu_interval_ticks: span,
            cpu_unavailable: unavailable,
            ..Default::default()
        };
        let gap = || tick(None, true);
        assert!(valid_counter_intervals(&[
            tick(None, false),
            gap(),
            tick(Some(2), false)
        ]));
        assert!(valid_counter_intervals(&[
            gap(),
            gap(),
            tick(Some(1), false)
        ]));
        assert!(!valid_counter_intervals(&[tick(Some(0), false)]));
        assert!(!valid_counter_intervals(&[tick(Some(1), true)]));
        assert!(!valid_counter_intervals(&[gap(), tick(Some(3), false)]));
        assert!(!valid_counter_intervals(&[
            gap(),
            tick(Some(2), false),
            tick(Some(2), false)
        ]));
    }

    #[test]
    fn only_legacy_notifications_allow_time_spent_persisting_the_bundle() {
        for legacy in [false, true] {
            assert!(duration_matches(100, 100, 100, legacy));
            assert!(duration_matches(100, 100, 105, legacy));
            assert!(!duration_matches(100, 99, 105, legacy));
            assert!(!duration_matches(100, 106, 105, legacy));
            assert!(!duration_matches(100, 100, 99, legacy));
        }
        assert!(duration_matches(100, 103, 105, true));
        assert!(duration_matches(100, 105, 105, true));
        assert!(!duration_matches(100, 103, 105, false));
    }

    fn preflight() -> PreflightCompleted {
        // Two minutes at 64 s per pass gives the mandatory two reservations.
        PreflightCompleted {
            risk: RiskClass::HeavyLoad,
            passed: true,
            findings: vec![PreflightFinding {
                check: "storage.wear".into(),
                severity: Severity::Warning,
                blocking: false,
                message: "Estimated logical writes".into(),
            }],
            estimated_duration_s: 128,
            estimated_bytes_written: 512 << 20,
            estimated_network_bytes: 0,
            estimated_peak_memory_bytes: 1 << 30,
            estimated_write_volume_bytes: (2 * (512 + 4800)) << 20,
        }
    }

    // Recompute the score, digest and signature after each mutation. This
    // leaves a self-consistent bundle even when the event budget is wrong.
    fn signed_replay(b: Bundle, checks: &[PreflightCompleted]) -> Result<VerifiedLog, LogError> {
        signed_replay_with(b, checks, |_| {})
    }

    fn signed_replay_with(
        b: Bundle,
        checks: &[PreflightCompleted],
        mutate: impl FnOnce(&mut Vec<(u64, Event)>),
    ) -> Result<VerifiedLog, LogError> {
        let (b, raw) = signed_stream(b, checks, mutate);
        let replay = verify(&b, &raw);
        let reader = std::io::BufReader::with_capacity(113, raw.as_bytes());
        let streamed = verify_reader(&b, reader);
        assert_eq!(
            streamed
                .as_ref()
                .map(|s| (s.events, s.telemetry_recomputed)),
            replay
                .as_ref()
                .map(|r| (r.events.len(), r.telemetry_recomputed)),
        );
        replay
    }

    fn signed_stream(
        b: Bundle,
        checks: &[PreflightCompleted],
        mutate: impl FnOnce(&mut Vec<(u64, Event)>),
    ) -> (Bundle, String) {
        let (b, raw) = make_signed_stream(b, checks, mutate);
        let outcome = crate::verify_offline(&b);
        assert_eq!(outcome.signature_valid, Some(true));
        assert_eq!(outcome.recomputation_matched, Some(true), "{outcome:?}");
        (b, raw)
    }

    // Also used to sign deliberately invalid summaries for negative tests.
    fn make_signed_stream(
        mut b: Bundle,
        checks: &[PreflightCompleted],
        mutate: impl FnOnce(&mut Vec<(u64, Event)>),
    ) -> (Bundle, String) {
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        let mut events = vec![(
            0,
            Event::RunCreated(RunCreated {
                profile: b.run.profile,
                modules: b.run.modules.clone(),
                agent_version: b.meta.agent_version.clone(),
                scoring_model: b.scores.scoring_model.clone(),
                environment_digest: b.run.environment_digest.clone(),
            }),
        )];
        events.push((
            0,
            Event::PreflightStarted(darcbench_protocol::events::PreflightStarted {
                checks: vec!["modules.selected".into()],
            }),
        ));
        events.extend(
            checks
                .iter()
                .cloned()
                .map(|c| (0, Event::PreflightCompleted(c))),
        );
        let mut modules_failed = 0;
        let mut modules_completed = 0;
        let mut elapsed = 0;
        for (i, m) in b.modules.iter().enumerate() {
            let lifecycle = |phase: Option<&str>| ModuleLifecycle {
                module: m.module.clone(),
                index: (i % b.run.modules.len()) as u32,
                total: b.run.modules.len() as u32,
                phase: phase.map(str::to_owned),
            };
            events.extend([
                (elapsed, Event::ModuleQueued(lifecycle(None))),
                (
                    elapsed,
                    Event::ModulePreparing(lifecycle(Some("calibration"))),
                ),
                (elapsed, Event::ModuleWarmup(lifecycle(Some("warmup")))),
                (elapsed, Event::ModuleStarted(lifecycle(Some("measure")))),
            ]);
            let mut work_ms = 0.0;
            for metric in &m.metrics {
                if matches!(
                    metric.key.as_str(),
                    "latency_read_4k.p99" | "latency_write_4k.p99" | "latency.small_p99"
                ) {
                    continue;
                }
                if matches!(m.module.id.as_str(), "cpu.mixed" | "memory.bandwidth") {
                    // Include every confirmed probe in the fixture clock.
                    // Older kernels use the Quick threshold, including in Endurance.
                    work_ms += if let Some(probes) = m.context.get("calibration_probes") {
                        probes[&metric.key]
                            .as_array()
                            .unwrap()
                            .iter()
                            .flat_map(|p| p["elapsed_ms"].as_array().unwrap())
                            .map(|ms| ms.as_f64().unwrap())
                            .sum::<f64>()
                    } else {
                        50.0
                    };
                } else if m.module.id.as_str() == "php.runtime" && metric.key != "startup.cold" {
                    // Two 100 ms calibration probes.
                    work_ms += 200.0;
                } else if metric.key == "async.fileio" {
                    work_ms += 100.0;
                } else if metric.key == "latency.small_mean" {
                    // Saturated at the first load, stable at the second.
                    work_ms += 600.0;
                } else if m.module.id.as_str() == "storage.mixed" {
                    // An uncapped one-operation probe selecting one operation
                    // needs more than 133 1/3 ms at the Quick target.
                    work_ms += match metric.key.as_str() {
                        "sequential_read.qd1" => 400.0 / 3.0,
                        // The 1, 16, 64 probe series also has a lower
                        // bound on the second timer. Allow a full target.
                        _ => 200.0,
                    };
                }
                for (rep, point) in metric.samples.iter().enumerate() {
                    work_ms += point.duration_ms;
                    events.push((
                        elapsed + work_ms as u64,
                        Event::ModuleSample(darcbench_protocol::events::ModuleSampleEvent {
                            module: m.module.id.clone(),
                            metric_key: metric.key.clone(),
                            rep: rep as u32,
                            warmup: point.warmup,
                            value: point.value,
                            unit: metric.unit.clone(),
                            duration_ms: point.duration_ms,
                            module_progress: 0.5,
                        }),
                    ));
                }
            }
            elapsed += m.duration_ms.ceil() as u64;
            let end = if m.status == ModuleStatus::Failed {
                modules_failed += 1;
                Event::ModuleFailed(ModuleFailedEvent {
                    module: m.module.clone(),
                    error: m.error.clone().unwrap(),
                    fatal: false,
                })
            } else if m.status == ModuleStatus::Cancelled {
                Event::ModuleCancelled(lifecycle(None))
            } else {
                modules_completed += 1;
                Event::ModuleCompleted(Box::new(ModuleCompletedEvent { result: m.clone() }))
            };
            events.push((elapsed, end));
        }
        events.push((
            b.run.duration_ms,
            Event::ScoreFinal(b.scores.to_event(false)),
        ));
        mutate(&mut events);
        let samples: Vec<TelemetrySnapshot> = events
            .iter()
            .filter_map(|(_, event)| {
                if let Event::ModuleTelemetry(tick) = event {
                    Some(serde_json::from_value(serde_json::to_value(tick).unwrap()).unwrap())
                } else {
                    None
                }
            })
            .collect();
        let windows = b.telemetry.cycle_windows;
        b.telemetry = TelemetrySummary::from_samples(&samples);
        b.telemetry.cycle_windows = windows;
        b.sustained_diagnosis = crate::diagnosis::diagnose_cycles(
            b.scores.sustained.as_ref(),
            &b.modules,
            &samples,
            &b.telemetry.cycle_windows,
        );
        fn line(b: &Bundle, seq: u64, mono_ms: u64, event: Event) -> String {
            let bytes = crate::canonical_json(&Envelope {
                protocol: b.meta.protocol.clone(),
                run_id: b.run.run_id.clone(),
                seq,
                ts: b.run.finished_at,
                mono_ms,
                event,
            })
            .unwrap();
            String::from_utf8(bytes).unwrap() + "\n"
        }
        b.run.event_count = events.len() as u64;
        let mut raw: String = events
            .into_iter()
            .enumerate()
            .map(|(i, (ms, event))| line(&b, i as u64, ms, event))
            .collect();
        b.run.events_digest = format!("sha256:{}", hex::encode(Sha256::digest(raw.as_bytes())));
        b.verdict = crate::validate_bundle(&b, false).verdict;
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        raw += &line(
            &b,
            b.run.event_count,
            b.run.duration_ms + 1,
            Event::ReportGenerated(ReportGenerated {
                formats: vec!["json".into(), "html".into()],
                bytes: serde_json::to_vec_pretty(&b).unwrap().len() as u64,
                bundle_sha256: b.digest().unwrap(),
            }),
        );
        let final_seq = b.run.event_count + 1;
        raw += &line(
            &b,
            final_seq,
            b.run.duration_ms + 1,
            Event::RunCompleted(RunCompleted {
                final_seq,
                state: b.run.state,
                duration_ms: b.run.duration_ms,
                verdict: b.verdict.clone(),
                modules_completed,
                modules_failed,
            }),
        );
        (b, raw)
    }

    #[test]
    fn v4_memory_binds_the_evidence_and_duration_to_the_preflight() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        let b = quick_bundle(fixture("memory.bandwidth"));
        let plan = &b.modules[0].context["plan"];
        let peak = plan["peak_alloc_bytes"].as_u64().unwrap();
        let reserve = plan["evidence_reserve_bytes"].as_u64().unwrap();
        let mut estimate = preflight();
        estimate.estimated_duration_s = 34;
        estimate.estimated_peak_memory_bytes = peak + reserve;
        check_disclosed_resources(&b, &estimate).unwrap();
        estimate.estimated_peak_memory_bytes -= 1;
        assert_eq!(
            check_disclosed_resources(&b, &estimate),
            Err(LogError::Preflight)
        );
        estimate.estimated_peak_memory_bytes += 1;
        estimate.estimated_duration_s += 1;
        assert_eq!(
            check_disclosed_resources(&b, &estimate),
            Err(LogError::Preflight)
        );
    }

    #[test]
    fn v4_cancelled_before_storage_still_binds_the_fill_time_to_the_signed_footprint() {
        for cpu_version in ["1.2.1", "2.0.0", "3.0.0", "4.0.0"] {
            check_cancelled_storage_footprint(cpu_version);
        }
    }

    fn check_cancelled_storage_footprint(cpu_version: &str) {
        use crate::evidence::{
            contract_tests::{cpu_fixture, fixture},
            io_tests::quick_bundle,
        };
        let mut b = quick_bundle(cpu_fixture(cpu_version));
        b.modules.push(fixture("memory.bandwidth"));
        b.run.modules.push(b.modules[1].module.clone());
        b.run.modules.push(fixture("storage.mixed").module);
        b.run.state = RunState::Cancelled;
        b.run.duration_ms = b.modules.iter().map(|m| m.duration_ms.ceil() as u64).sum();
        let mut estimate = preflight();
        estimate.estimated_write_volume_bytes /= 2;
        // One second of storage fill at 512 MiB. A coherent pair for
        // 2 GiB must still fail when the signed footprint is unchanged.
        for (seconds, bytes, valid) in [(64, 4_122_624_u64, true), (67, 4_141_056, false)] {
            estimate.estimated_duration_s = seconds;
            b.modules[1].context["plan"]["evidence_reserve_bytes"] = bytes.into();
            let result = signed_replay(b.clone(), &[estimate.clone()]).map(|_| ());
            assert_eq!(
                result,
                if valid {
                    Ok(())
                } else {
                    Err(LogError::Preflight)
                }
            );
        }
    }

    #[test]
    fn signed_preflight_covers_the_peak_of_every_completed_memory_shape() {
        let b = endurance_bundle(2);
        let peak = b
            .modules
            .iter()
            .find(|m| m.module.id.as_str() == "memory.bandwidth")
            .unwrap()
            .context["plan"]["peak_alloc_bytes"]
            .as_u64()
            .unwrap();
        assert!(peak > 0);
        for announced in [peak, peak + 1, peak - 1, 0] {
            let mut check = preflight();
            check.estimated_peak_memory_bytes = announced;
            let replay = signed_replay(b.clone(), &[check]).map(|_| ());
            if announced < peak {
                assert_eq!(replay, Err(LogError::Preflight));
            } else {
                replay.unwrap();
            }
        }
    }

    #[test]
    fn even_a_failed_network_request_needs_a_disclosed_allowance() {
        for version in ["4.0.0", "4.0.1"] {
            failed_network_request_needs_an_allowance(version);
        }
    }

    fn failed_network_request_needs_an_allowance(version: &str) {
        let mut m = endurance_bundle(2).modules.remove(0);
        m.module.id = darcbench_protocol::ModuleId::new("network.transfer").unwrap();
        m.module.version = version.into();
        m.status = ModuleStatus::Failed;
        m.error = Some("HTTP 429".into());
        m.warnings.clear();
        m.context.clear();
        m.metrics.clear();
        m.context.insert(
            "transfer_partial".into(),
            serde_json::json!({
                "ceiling_bytes":536870912, "bytes_spent":43,"refused_status":429
            }),
        );
        let mut b = crate::evidence::io_tests::quick_bundle(m);
        b.run.state = RunState::Failed;
        let mut check = preflight();
        check.estimated_network_bytes = 512 << 20;
        check.findings.clear();
        check.findings.push(PreflightFinding {
            check: "network.egress".into(),
            severity: Severity::Warning,
            blocking: false,
            message: "HTTP response allowance".into(),
        });
        signed_replay(b.clone(), &[check.clone()]).unwrap();
        for amount in [0, 43, (512 << 20) - 1, (512 << 20) + 1] {
            let mut wrong = check.clone();
            wrong.estimated_network_bytes = amount;
            assert_eq!(
                signed_replay(b.clone(), &[wrong]).map(|_| ()),
                Err(LogError::Preflight)
            );
        }
        let mut duplicate = check.clone();
        duplicate.findings.push(check.findings[0].clone());
        assert_eq!(
            signed_replay(b.clone(), &[duplicate]).map(|_| ()),
            Err(LogError::Preflight)
        );
        check.findings[0].severity = Severity::Info;
        assert_eq!(
            signed_replay(b.clone(), &[check.clone()]).map(|_| ()),
            Err(LogError::Preflight)
        );
        check.findings.clear();
        assert_eq!(
            signed_replay(b, &[check]).map(|_| ()),
            Err(LogError::Preflight)
        );
    }

    #[test]
    fn prepared_replay_matches_every_selected_envelope_across_batch_boundaries() {
        use std::io::Cursor;
        let (bundle, raw) = signed_stream(endurance_bundle(2), &[preflight()], |_| {});
        let authenticated = crate::AuthenticatedBundle::try_from(bundle.clone()).unwrap();
        let expected = verify(&bundle, &raw).unwrap().events;
        assert!(expected.len() > 128);
        let ordered = expected
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        for text in [raw.clone(), raw.trim_end().replace('\n', "\r\n"), ordered] {
            for after in [
                None,
                Some(0),
                Some(126),
                Some(127),
                Some(128),
                Some(u64::MAX),
            ] {
                let mut reader = Cursor::new(format!("prefix{text}").into_bytes());
                reader.set_position(6);
                let mut checked = authenticated.prepare_replay(reader.clone(), after).unwrap();
                let mut replay = prepare_replay(&bundle, reader, after).unwrap();
                let mut actual = Vec::new();
                while let Some(batch) = replay
                    .next_batch(|seq, kind, json| {
                        let event: Envelope = serde_json::from_str(json).unwrap();
                        assert_eq!(event.seq, seq);
                        assert_eq!(event.kind(), kind);
                        assert_eq!(serde_json::to_string(&event).unwrap(), json);
                        event
                    })
                    .unwrap()
                {
                    assert!(!batch.is_empty() && batch.len() <= 128);
                    let same = checked
                        .next_batch(|_, _, json| serde_json::from_str::<Envelope>(json).unwrap())
                        .unwrap()
                        .unwrap();
                    assert_eq!(same, batch);
                    actual.extend(batch);
                }
                assert!(replay.next_batch(|_, _, _| ()).unwrap().is_none());
                assert!(checked.next_batch(|_, _, _| ()).unwrap().is_none());
                assert!(actual
                    .iter()
                    .eq(expected.iter().filter(|e| after.is_none_or(|a| e.seq > a))));
            }
        }
        for after in [None, Some(u64::MAX)] {
            let tampered = raw.replacen(r#""seq":0"#, r#""seq":0,"extra":true"#, 1);
            assert!(matches!(
                authenticated.prepare_replay(Cursor::new(tampered.as_bytes()), after),
                Err(LogError::Digest)
            ));
            assert!(matches!(
                prepare_replay(&bundle, Cursor::new(tampered), after),
                Err(LogError::Digest)
            ));
            let missing_tail = raw
                .lines()
                .take(expected.len() - 1)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(matches!(
                authenticated.prepare_replay(Cursor::new(missing_tail.as_bytes()), after),
                Err(LogError::Count)
            ));
            assert!(matches!(
                prepare_replay(&bundle, Cursor::new(missing_tail), after),
                Err(LogError::Count)
            ));
        }
    }

    #[test]
    fn replay_never_forwards_extra_fields_from_an_unsigned_notification() {
        let (bundle, raw) = signed_stream(endurance_bundle(2), &[preflight()], |_| {});
        let envelopes = verify(&bundle, &raw).unwrap().events;
        let mut ordered: Vec<_> = envelopes
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        let expected = ordered.last().unwrap().clone();
        let last = ordered.last_mut().unwrap();
        assert_eq!(last.pop(), Some('}'));
        last.push_str(r#","extra":"private value"}"#);
        let mut replay = prepare_replay(
            &bundle,
            std::io::Cursor::new(ordered.join("\r\n")),
            Some(bundle.run.event_count),
        )
        .unwrap();
        let frames = replay
            .next_batch(|_, _, json| json.to_owned())
            .unwrap()
            .unwrap();
        assert_eq!(frames, [expected]);
    }

    #[test]
    fn combined_verification_binds_only_this_bundle_and_checks_the_terminal_digest() {
        let (mut b, raw) = signed_stream(endurance_bundle(2), &[preflight()], |_| {});
        let digest = b.digest().unwrap();
        let (expected, event) = verify_recording(&b, raw.as_bytes());
        let owned = crate::AuthenticatedBundle::try_from(b.clone()).unwrap();
        let (rechecked, replay) = owned.verify_recording(raw.as_bytes());
        assert_eq!(rechecked, expected);
        assert_eq!(replay, event);
        assert_eq!(expected, crate::verify_offline(&b));
        assert_eq!(event, verify_reader(&b, raw.as_bytes()));
        assert_eq!(
            owned.recording_tail(raw.as_bytes()).unwrap().summary,
            *event.as_ref().unwrap()
        );
        assert_eq!(event.unwrap().bundle_digest, digest);
        let altered = raw.replace(&digest, "different report");
        let changed = raw.replacen(r#""seq":0"#, r#""seq":0,"other":true"#, 1);
        for (data, reason) in [
            (altered.as_bytes(), LogError::Terminal),
            (changed.as_bytes(), LogError::Digest),
            (&[][..], LogError::Count),
        ] {
            let (checked, log) = verify_recording(&b, data);
            assert_eq!(checked, expected);
            let (rechecked, replay) = owned.verify_recording(data);
            assert_eq!(rechecked, expected);
            assert_eq!(replay, log);
            assert_eq!(owned.recording_tail(data).err().as_ref(), Some(&reason));
            assert_eq!(log, Err(reason));
        }

        b.run.event_count += 1;
        for unsigned in [false, true] {
            if unsigned {
                b.signature = None;
            }
            assert!(crate::AuthenticatedBundle::try_from(b.clone()).is_err());
            let mut unread = std::io::Cursor::new(raw.as_bytes());
            let (checked, events) = verify_recording(&b, &mut unread);
            assert_eq!(checked.signature_valid, Some(false));
            assert_eq!(events, Err(LogError::Signature));
            assert_eq!(verify_reader(&b, &mut unread), Err(LogError::Signature));
            assert_eq!(
                verify_replay(&b, &mut unread, None).unwrap_err(),
                LogError::Signature
            );
            assert_eq!(unread.position(), 0);
        }
    }

    #[test]
    fn duplicate_keys_do_not_replay_as_the_original_event() {
        let (bundle, raw) = signed_stream(endurance_bundle(2), &[preflight()], |_| {});
        let original = verify_reader(&bundle, raw.as_bytes()).unwrap();
        let spaced = raw
            .lines()
            .map(|row| format!(" {row} \n"))
            .collect::<String>();
        assert_eq!(verify_reader(&bundle, spaced.as_bytes()).unwrap(), original);
        let rows: Vec<_> = raw.lines().collect();
        let last = rows.len() - 1;
        for (i, key, injected) in [
            (0, r#""seq":"#, r#""seq":90,"seq":"#),
            (0, r#""seq":"#, r#""s\u0065q":90,"seq":"#),
            (0, r#""id":"#, r#""id":"other","id":"#),
            (last - 1, r#""seq":"#, r#""seq":90,"seq":"#),
            (last, r#""seq":"#, r#""seq":90,"seq":"#),
        ] {
            let old = rows[i];
            let new = old.replacen(key, injected, 1);
            assert_ne!(new, old);
            let mut changed = rows.clone();
            changed[i] = &new;
            let changed = changed.join("\n");
            assert_eq!(
                verify_reader(&bundle, changed.as_bytes()),
                Err(LogError::Event(i + 1))
            );
            assert_eq!(
                verify(&bundle, &changed).unwrap_err(),
                LogError::Event(i + 1)
            );
        }
    }

    #[test]
    fn an_unterminated_event_cannot_buffer_an_entire_stream() {
        let (bundle, _) = signed_stream(endurance_bundle(2), &[preflight()], |_| {});
        let mut reader =
            std::io::BufReader::new(std::io::repeat(b' ').take(MAX_EVENT_BYTES as u64 * 2));
        assert_eq!(
            verify_reader(&bundle, &mut reader),
            Err(LogError::TooLarge(1))
        );
        assert!(reader.get_ref().limit() > 0);
    }

    #[test]
    fn resumed_replay_retains_only_the_tail_but_checks_the_whole_log() {
        let (bundle, raw) = signed_stream(endurance_bundle(2), &[preflight()], |_| {});
        let full = verify(&bundle, &raw).unwrap();
        let last = full.events.len() - 1;
        for index in [0, last / 2, last - 2, last - 1, last] {
            let reader = std::io::BufReader::with_capacity(113, raw.as_bytes());
            let replay = verify_replay(&bundle, reader, Some(full.events[index].seq)).unwrap();
            assert_eq!(replay.events, full.events[index + 1..]);
            assert_eq!(replay.telemetry_recomputed, full.telemetry_recomputed);
        }
        let empty = verify_replay(&bundle, raw.as_bytes(), Some(u64::MAX)).unwrap();
        assert_eq!(empty.events.capacity(), 0);

        // A field missing from the typed envelope still contributes to the
        // digest, even when the client already has the entire signed prefix.
        let changed = raw.replacen(r#""seq":0"#, r#""seq":0,"extension":true"#, 1);
        assert_eq!(
            verify_replay(&bundle, changed.as_bytes(), Some(bundle.run.event_count)).unwrap_err(),
            LogError::Digest
        );
        let truncated = raw.trim_end().rsplit_once('\n').unwrap().0;
        assert_eq!(
            verify_replay(&bundle, truncated.as_bytes(), Some(u64::MAX)).unwrap_err(),
            LogError::Count
        );
    }

    #[test]
    fn verification_requires_a_clean_end_of_stream() {
        use std::io::{self, BufReader, Read};
        struct Unreadable;
        impl Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("synthetic read failure"))
            }
        }
        let (b, raw) = signed_stream(endurance_bundle(2), &[preflight()], |_| {});
        let summary = verify_reader(&b, raw.as_bytes()).unwrap();
        for bytes in [
            raw.trim_end().as_bytes(),
            raw.replace('\n', "\r\n").as_bytes(),
        ] {
            assert_eq!(
                verify_reader(&b, BufReader::with_capacity(7, bytes)).unwrap(),
                summary
            );
        }
        let broken = BufReader::new(raw.as_bytes().chain(Unreadable));
        assert_eq!(
            verify_reader(&b, broken),
            Err(LogError::Read(summary.events + 1))
        );
        let late = BufReader::new(raw.as_bytes().chain(&b"{}"[..]));
        assert_eq!(verify_reader(&b, late), Err(LogError::Count));
        let truncated = raw.trim_end().rsplit_once('\n').unwrap().0;
        assert_eq!(
            verify_reader(&b, truncated.as_bytes()),
            Err(LogError::Count)
        );
    }

    #[test]
    fn even_a_resigned_prefix_must_reproduce_the_streamed_observations() {
        let replay = |mutate: fn(&mut Vec<(u64, Event)>)| {
            signed_replay_with(endurance_bundle(2), &[preflight()], mutate).map(|_| ())
        };
        replay(|_| {}).unwrap();
        for id in ["cpu.mixed", "memory.bandwidth", "storage.mixed"] {
            let result = signed_replay_with(endurance_bundle(2), &[preflight()], |events| {
                let i = events
                    .iter()
                    .rposition(
                        |(_, e)| matches!(e, Event::ModuleSample(s) if s.module.as_str() == id),
                    )
                    .unwrap();
                events.remove(i);
            });
            assert_eq!(result.unwrap_err(), LogError::Attempts, "{id}");
        }
        assert_eq!(
            replay(|events| {
                events.insert(7, events[7].clone());
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(
            replay(|events| {
                let (left, right) = events.split_at_mut(8);
                std::mem::swap(&mut left[7].1, &mut right[0].1);
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(
            replay(|events| {
                let (_, sample) = events.remove(7);
                events.insert(3, (0, sample));
            }),
            Err(LogError::Attempts)
        );

        type Change = fn(&mut darcbench_protocol::events::ModuleSampleEvent);
        for change in [
            (|s| s.module = "web.static".parse().unwrap()) as Change,
            |s| s.metric_key.push('x'),
            |s| s.unit.push('x'),
            |s| s.value += 1.0,
            |s| s.duration_ms += 1.0,
            |s| s.warmup = !s.warmup,
            |s| s.rep = 0,
            |s| s.module_progress = 1.1,
        ] {
            let result = signed_replay_with(endurance_bundle(2), &[preflight()], |events| {
                if let Event::ModuleSample(sample) = &mut events[8].1 {
                    assert!(!sample.warmup);
                    assert_eq!(sample.rep, 1);
                    change(sample);
                }
            });
            assert_eq!(result.unwrap_err(), LogError::Attempts);
        }
    }

    #[test]
    fn service_series_require_only_the_observations_emitted_by_the_harness() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        for id in ["web.static", "php.runtime", "node.runtime"] {
            let b = quick_bundle(fixture(id));
            signed_replay(b.clone(), &[preflight()]).unwrap();
            for last in [false, true] {
                let changed = signed_replay_with(b.clone(), &[preflight()], |events| {
                    let mut samples = events.iter_mut().filter_map(|(_, e)| match e {
                        Event::ModuleSample(s) => Some(s),
                        _ => None,
                    });
                    let sample = if last {
                        samples.next_back()
                    } else {
                        samples.next()
                    }
                    .unwrap();
                    sample.value += 1.0;
                });
                assert_eq!(changed.map(|_| ()), Err(LogError::Attempts), "{id}");
            }
        }
    }

    #[test]
    fn recorded_service_probes_have_to_fit_before_the_first_invocation() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        for (id, key) in [
            ("php.runtime", "json.encode"),
            ("node.runtime", "async.fileio"),
            ("web.static", "latency.small_mean"),
        ] {
            let b = quick_bundle(fixture(id));
            signed_replay(b.clone(), &[preflight()]).unwrap();
            let replay =
                signed_replay_with(b, &[preflight()], |events| {
                    let (time, _) = events.iter_mut().find(|(_, event)| {
                    matches!(event, Event::ModuleSample(s) if s.metric_key == key)
                }).unwrap();
                    *time -= 1;
                });
            assert_eq!(replay.map(|_| ()), Err(LogError::Attempts), "{id}");
        }
    }

    #[test]
    fn a_withheld_runtime_metric_does_not_erase_the_observations() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        let mut b = quick_bundle(fixture("php.runtime"));
        let log = signed_replay(b.clone(), &[preflight()]).unwrap();
        let original: Vec<_> = log
            .events
            .into_iter()
            .filter_map(|e| match e.event {
                Event::ModuleSample(s) if s.metric_key == "json.encode" => {
                    Some((e.mono_ms, Event::ModuleSample(s)))
                }
                _ => None,
            })
            .collect();
        assert_eq!(original.len(), 6);
        let m = &mut b.modules[0];
        m.metrics.remove(0);
        m.status = ModuleStatus::Degraded;
        m.warnings.push(darcbench_protocol::metrics::Warning {
            code: darcbench_protocol::metrics::WarningCode::ValidationFailed,
            message: "checksum mismatch".into(),
            metric_key: Some("json.encode".into()),
        });
        assert_eq!(
            signed_replay(b.clone(), &[preflight()]).map(|_| ()),
            Err(LogError::Attempts)
        );
        let replay = |factor| {
            signed_replay_with(b.clone(), &[preflight()], |events| {
                let offset = original.last().unwrap().0;
                for (ms, _) in events
                    .iter_mut()
                    .skip(7)
                    .take_while(|(_, e)| matches!(e, Event::ModuleSample(_)))
                {
                    *ms += offset;
                }
                let mut series = original.clone();
                for (_, event) in &mut series {
                    if let Event::ModuleSample(s) = event {
                        s.value *= factor;
                    }
                }
                events.splice(7..7, series);
            })
            .map(|_| ())
        };
        replay(1.0).unwrap();
        // A constant integer count can still contradict the signed probes.
        assert_eq!(replay(2.0), Err(LogError::Attempts));
    }

    #[test]
    fn a_validation_warning_cannot_hide_five_measured_cold_starts() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        use darcbench_protocol::metrics::{Warning, WarningCode};
        for id in ["php.runtime", "node.runtime"] {
            let mut b = quick_bundle(fixture(id));
            let log = signed_replay(b.clone(), &[preflight()]).unwrap();
            let cold: Vec<_> = log
                .events
                .into_iter()
                .filter_map(|e| match e.event {
                    Event::ModuleSample(s) if s.metric_key == "startup.cold" => {
                        Some((e.mono_ms, Event::ModuleSample(s)))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(cold.len(), 6);
            let m = &mut b.modules[0];
            m.metrics.retain(|metric| metric.key != "startup.cold");
            m.status = ModuleStatus::Degraded;
            m.warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                message: "too few usable measurements".into(),
                metric_key: Some("startup.cold".into()),
            });
            let replay = signed_replay_with(b, &[preflight()], |events| {
                let at = events
                    .iter()
                    .position(|(_, e)| matches!(e, Event::ModuleCompleted(_)))
                    .unwrap();
                events.splice(at..at, cold);
            });
            assert_eq!(replay.map(|_| ()), Err(LogError::Attempts));
        }
    }

    #[test]
    fn only_a_checked_interrupted_stream_reports_its_last_observation() {
        // Keep one full cycle before the interruption. The scheduled
        // samples from its completed attempts must never enter the count.
        let mut b = endurance_bundle(2);
        b.run.state = RunState::Cancelled;
        b.modules.truncate(4);
        let attempt = &mut b.modules[3];
        attempt.status = ModuleStatus::Cancelled;
        attempt.metrics.clear();
        attempt.warnings.clear();
        attempt.context.clear();
        let (empty, raw) = signed_stream(b.clone(), &[preflight()], |_| {});
        assert!(verify_reader(&empty, raw.as_bytes())
            .unwrap()
            .interrupted_streams
            .is_empty());

        let (b, raw) = signed_stream(b, &[preflight()], |events| {
            let i = events
                .iter()
                .rposition(|(_, e)| matches!(e, Event::ModuleStarted(_)))
                .unwrap();
            let start = events[i].0;
            let samples = (0..3).map(|rep| {
                (
                    start + (1 + u64::from(rep)) * 250,
                    Event::ModuleSample(ModuleSampleEvent {
                        module: "storage.mixed".parse().unwrap(),
                        metric_key: "sequential_read.qd1".into(),
                        unit: "MiB/s".into(),
                        rep,
                        value: 100.0,
                        warmup: rep == 0,
                        duration_ms: 250.0,
                        module_progress: 0.01,
                    }),
                )
            });
            events.splice(i + 1..i + 1, samples);
        });
        let checked =
            verify_reader(&b, std::io::BufReader::with_capacity(37, raw.as_bytes())).unwrap();
        assert_eq!(checked.interrupted_streams.len(), 1);
        let row = &checked.interrupted_streams[0];
        assert_eq!(row.module.as_str(), "storage.mixed");
        assert_eq!((row.cycle, row.status), (1, ModuleStatus::Cancelled));
        assert_eq!(
            (row.warmup_events, row.measured_events, row.zero_values),
            (1, 2, 0)
        );
        assert_eq!(row.last_metric, "sequential_read.qd1");
        assert_eq!((row.last_rep, row.last_warmup), (2, false));
        let last = raw.lines().nth(row.last_seq as usize).unwrap();
        let event: Envelope = serde_json::from_str(last).unwrap();
        assert!(matches!(event.event, Event::ModuleSample(s) if s.rep == row.last_rep));
        // Even a valid prefix is unavailable after a missing terminal.
        let (truncated, _) = raw.trim_end().rsplit_once('\n').unwrap();
        assert!(verify_reader(&b, truncated.as_bytes()).is_err());
    }

    #[test]
    fn interrupted_attempts_preserve_the_last_streamed_prefix() {
        let mut b = endurance_bundle(1);
        b.run.state = RunState::Cancelled;
        b.modules.truncate(1);
        let attempt = &mut b.modules[0];
        attempt.status = ModuleStatus::Cancelled;
        attempt.metrics.clear();
        attempt.warnings.clear();
        attempt.context.clear();
        let replay = |module: &str, clock, change: fn(&mut ModuleSampleEvent)| {
            signed_replay_with(b.clone(), &[preflight()], |events| {
                events.insert(
                    7,
                    (
                        clock,
                        Event::ModuleSample(darcbench_protocol::events::ModuleSampleEvent {
                            module: module.parse().unwrap(),
                            metric_key: "sequential_read.qd1".into(),
                            unit: "MiB/s".into(),
                            rep: 0,
                            value: 100.0,
                            warmup: true,
                            duration_ms: 250.0,
                            module_progress: 0.01,
                        }),
                    ),
                );
                let Event::ModuleSample(sample) = &mut events[7].1 else {
                    unreachable!();
                };
                change(sample);
            })
            .map(|_| ())
        };
        replay("storage.mixed", 250, |_| {}).unwrap();
        assert_eq!(replay("cpu.mixed", 250, |_| {}), Err(LogError::Attempts));
        assert!(replay("storage.mixed", 0, |_| {}).is_err());
        type Change = fn(&mut ModuleSampleEvent);
        for change in [
            (|s| s.metric_key = "sequential_write.qd1".into()) as Change,
            |s| {
                s.metric_key = "random_read_4k.qd16".into();
                s.unit = "IOPS".into();
            },
            |s| s.unit = "IOPS".into(),
            |s| s.warmup = false,
            |s| s.rep = 1,
            |s| s.value = 99.5,
            |s| s.value = 8196.0,
        ] {
            assert_eq!(
                replay("storage.mixed", 250, change),
                Err(LogError::Attempts)
            );
        }
    }

    #[test]
    fn partial_runs_charge_the_probes_proven_by_the_first_observation() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        for (id, key, value, floor) in [
            ("cpu.mixed", "crypto_sha256.single", 20.0, 100),
            ("memory.bandwidth", "sequential_read.single", 1000.0, 100),
            // The final count alone cannot prove that a search at its cap
            // reached the timing threshold.
            ("cpu.mixed", "crypto_sha256.single", 5.0 * 16_777_216.0, 0),
        ] {
            let mut b = quick_bundle(fixture(id));
            b.run.state = RunState::Cancelled;
            let m = &mut b.modules[0];
            m.status = ModuleStatus::Cancelled;
            m.context.clear();
            m.metrics.clear();
            m.warnings.clear();
            let replay = |ms| {
                signed_replay_with(b.clone(), &[preflight()], |events| {
                    events.insert(
                        7,
                        (
                            ms,
                            Event::ModuleSample(ModuleSampleEvent {
                                module: id.parse().unwrap(),
                                metric_key: key.into(),
                                unit: "MiB/s".into(),
                                rep: 0,
                                value,
                                warmup: true,
                                duration_ms: 200.0,
                                module_progress: 0.01,
                            }),
                        ),
                    );
                })
                .map(|_| ())
            };
            replay(200 + floor).unwrap();
            assert_eq!(replay(199 + floor), Err(LogError::Attempts), "{key}");
        }
    }

    #[test]
    fn interrupted_web_latency_cannot_skip_the_first_full_probe() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        let mut b = quick_bundle(fixture("web.static"));
        let events = signed_replay(b.clone(), &[preflight()]).unwrap().events;
        let mut prefix = Vec::new();
        for e in events {
            if let Event::ModuleSample(s) = e.event {
                let stop = s.metric_key == "latency.small_mean";
                prefix.push((e.mono_ms, Event::ModuleSample(s)));
                if stop {
                    break;
                }
            }
        }
        assert_eq!(prefix.len(), 31);
        b.run.state = RunState::Cancelled;
        let m = &mut b.modules[0];
        m.status = ModuleStatus::Cancelled;
        m.metrics.clear();
        m.context.clear();
        m.warnings.clear();
        let replay = |remove_ms| {
            signed_replay_with(b.clone(), &[preflight()], |events| {
                let mut points = prefix.clone();
                // Completed fixture used two 300 ms probes.
                points.last_mut().unwrap().0 -= remove_ms;
                events.splice(7..7, points);
            })
            .map(|_| ())
        };
        replay(300).unwrap();
        assert_eq!(replay(301), Err(LogError::Attempts));
    }

    #[test]
    fn each_uncapped_search_precedes_its_first_sample() {
        for id in ["cpu.mixed", "memory.bandwidth"] {
            // Leave the closing clock unchanged. Total module duration alone
            // would accept this time borrowed from an earlier metric.
            let result = signed_replay_with(endurance_bundle(2), &[preflight()], |events| {
                let (clock,_) = events.iter_mut().filter(|(_,event)|
                    matches!(event,Event::ModuleSample(s) if s.module.as_str() == id && s.warmup && s.rep == 0)
                ).nth(1).unwrap();
                *clock -= 50;
            });
            assert_eq!(result.unwrap_err(), LogError::Attempts, "{id}");
        }
    }

    #[test]
    fn a_pause_between_synchronous_samples_must_fit_inside_the_attempt() {
        let mut b = endurance_bundle(1);
        b.run.state = RunState::Cancelled;
        b.modules.truncate(1);
        let attempt = &mut b.modules[0];
        attempt.status = ModuleStatus::Cancelled;
        attempt.duration_ms = 250.0;
        attempt.metrics.clear();
        attempt.warnings.clear();
        attempt.context.clear();
        let replay = |second| {
            signed_replay_with(b.clone(), &[preflight()], |events| {
                events[7].0 = 5_000;
                for (rep, clock) in [150, second].into_iter().enumerate() {
                    events.insert(
                        7 + rep,
                        (
                            clock,
                            Event::ModuleSample(darcbench_protocol::events::ModuleSampleEvent {
                                module: "storage.mixed".parse().unwrap(),
                                metric_key: "sequential_read.qd1".into(),
                                unit: "MiB/s".into(),
                                rep: rep as u32,
                                value: 100.0,
                                warmup: rep == 0,
                                duration_ms: 100.0,
                                module_progress: 0.01,
                            }),
                        ),
                    );
                }
            })
            .map(|_| ())
        };
        // A delay after the second event could lie outside the timer.
        replay(300).unwrap();
        assert_eq!(replay(301), Err(LogError::Attempts));
        assert_eq!(replay(5_000), Err(LogError::Attempts));
    }

    #[test]
    fn every_serial_sample_must_fit_when_it_is_emitted() {
        let replay = |first, second| {
            signed_replay_with(endurance_bundle(2), &[preflight()], |events| {
                events[7].0 = first;
                events[8].0 = second;
            })
            .map(|_| ())
        };
        // The one-operation probe that selects one operation for a 200 ms
        // target took at least 200 / 1.5 ms, before either 100 ms sample.
        assert_eq!(replay(100, 200), Err(LogError::Attempts));
        assert_eq!(replay(232, 333), Err(LogError::Attempts));
        replay(233, 333).unwrap();
        assert!(replay(233, 234).is_err());
        // Earlier setup time cannot count toward a later observation.
        assert!(replay(323, 333).is_err());
        // Clock fractions must carry across successive observations.
        let fractional = |second| {
            let mut b = endurance_bundle(2);
            let read = &mut b.modules[0].metrics[0];
            read.value = 1000.0 / 100.75;
            read.summary = darcbench_protocol::stats::summarize(&[read.value; 5]).unwrap();
            for point in &mut read.samples {
                point.value = read.value;
                point.duration_ms = 100.75;
            }
            signed_replay_with(b, &[preflight()], |events| {
                events[8].0 = second;
            })
            .map(|_| ())
        };
        fractional(334).unwrap();
        assert!(fractional(333).is_err());
    }

    #[test]
    fn provisional_scores_are_checked_at_their_exact_prefix() {
        let replay = |change: &str| {
            let b = endurance_bundle(2);
            let model = ScoringModel::current();
            let scores: Vec<_> = (1..=b.modules.len())
                .map(|n| {
                    model
                        .score_run(b.run.profile, &b.modules[..n])
                        .to_event(true)
                })
                .collect();
            signed_replay_with(b, &[preflight()], |events| {
                let mut next = 0;
                for (ms, event) in std::mem::take(events) {
                    let complete = matches!(event, Event::ModuleCompleted(_));
                    events.push((ms, event));
                    if !complete {
                        continue;
                    }
                    let mut score = scores[next].clone();
                    next += 1;
                    if next == 1 {
                        match change {
                            "later result" => score = scores[1].clone(),
                            "final" => score.provisional = false,
                            "calibration" => score.uncalibrated = false,
                            "model" => score.scoring_model = "dbs/0.1.0-dev".into(),
                            "total" => score.total = Some(1.0),
                            "rounding" => score.categories[0].score *= 1.0 + 1e-12,
                            "score" => score.categories[0].score *= 1.1,
                            "weight" => score.categories[0].weight = 0.0,
                            "label" => score.categories[0].label.clear(),
                            "duplicate" => {
                                events.push((ms, Event::ScoreProvisional(score.clone())))
                            }
                            "early" => {
                                let done = events.pop().unwrap();
                                events.push((ms, Event::ScoreProvisional(score)));
                                events.push(done);
                                continue;
                            }
                            "omitted" => continue,
                            _ => {}
                        }
                    }
                    events.push((ms, Event::ScoreProvisional(score)));
                }
            })
            .map(|_| ())
        };
        replay("unchanged").unwrap();
        replay("rounding").unwrap();
        for change in [
            "early",
            "duplicate",
            "omitted",
            "final",
            "later result",
            "calibration",
            "model",
            "total",
            "score",
            "weight",
            "label",
        ] {
            assert_eq!(replay(change), Err(LogError::Provisional), "{change}");
        }
    }

    #[test]
    fn auxiliary_events_cannot_name_undeclared_modules_or_future_sequences() {
        use darcbench_protocol::events::{Heartbeat, ModuleWarningEvent};
        let replay = |event| {
            signed_replay_with(endurance_bundle(2), &[preflight()], |events| {
                events.insert(7, (0, event));
            })
            .map(|_| ())
        };
        let pulse = |last_seq| {
            Event::Heartbeat(Heartbeat {
                last_seq,
                state: RunState::Running,
            })
        };
        replay(pulse(5)).unwrap();
        assert_eq!(replay(pulse(7)), Err(LogError::Attempts));
        let warning = |module| {
            Event::ModuleWarning(ModuleWarningEvent {
                module: darcbench_protocol::ModuleId::new(module).unwrap(),
                warning: darcbench_protocol::metrics::Warning {
                    code: darcbench_protocol::metrics::WarningCode::ExternalLoad,
                    metric_key: None,
                    message: "load".into(),
                },
            })
        };
        replay(warning("storage.mixed")).unwrap();
        assert_eq!(replay(warning("network.transfer")), Err(LogError::Attempts));
    }

    #[test]
    fn lifecycle_coordinates_and_elapsed_time_are_independent_of_the_final_score() {
        let replay = |mutate: fn(&mut Vec<(u64, Event)>)| {
            signed_replay_with(endurance_bundle(2), &[preflight()], mutate).map(|_| ())
        };
        replay(|_| {}).unwrap();
        assert_eq!(
            replay(|events| {
                if let Event::ModulePreparing(info) = &mut events[4].1 {
                    info.phase = Some("measure".into());
                }
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(
            replay(|events| {
                if let Event::ModuleStarted(info) = &mut events[6].1 {
                    info.index = 1;
                }
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(
            replay(|events| {
                if let Event::ModuleWarmup(info) = &mut events[5].1 {
                    info.total += 1;
                }
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(replay(|events| events.swap(3, 4)), Err(LogError::Attempts));
        assert_eq!(
            replay(|events| {
                events
                    .iter_mut()
                    .find(|(_, e)| matches!(e, Event::ModuleCompleted(_)))
                    .unwrap()
                    .0 -= 2;
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(
            replay(|events| {
                events.last_mut().unwrap().0 += 1;
            }),
            Err(LogError::Attempts)
        );
    }

    #[test]
    fn cycle_windows_track_observed_ticks_including_one_pending_emission() {
        let replay = |start, end| {
            let mut b = endurance_bundle(2);
            b.telemetry.cycle_windows[0].start = start;
            b.telemetry.cycle_windows[0].end = end;
            b.telemetry.cycle_windows[1].start = 2;
            b.telemetry.cycle_windows[1].end = 2;
            signed_replay_with(b, &[preflight()], |events| {
                let tick = || {
                    (
                        0,
                        Event::ModuleTelemetry(
                            serde_json::from_value(
                                serde_json::to_value(TelemetrySnapshot::default()).unwrap(),
                            )
                            .unwrap(),
                        ),
                    )
                };
                events.splice(7..7, [tick(), tick()]);
            })
            .map(|_| ())
        };
        replay(0, 2).unwrap();
        replay(1, 2).unwrap();
        assert_eq!(replay(2, 2), Err(LogError::Telemetry));
        assert_eq!(replay(0, 1), Err(LogError::Telemetry));
        let mut b = endurance_bundle(2);
        b.telemetry.cycle_windows[0].end = 1;
        b.telemetry.cycle_windows[1].start = 1;
        b.telemetry.cycle_windows[1].end = 1;
        let result = signed_replay_with(b, &[preflight()], |events| {
            let mut tick: Box<darcbench_protocol::events::TelemetryEvent> =
                serde_json::from_value(serde_json::to_value(TelemetrySnapshot::default()).unwrap())
                    .unwrap();
            tick.module = Some(darcbench_protocol::ModuleId::new("network.transfer").unwrap());
            events.insert(7, (0, Event::ModuleTelemetry(tick)));
        });
        assert_eq!(result.unwrap_err(), LogError::Telemetry);
    }

    #[test]
    fn endurance_reserves_before_each_cycle_and_refunds_only_accounted_passes() {
        let mut b = endurance_bundle(3);
        assert_eq!(b.modules[0].status, ModuleStatus::Degraded);
        signed_replay(b.clone(), &[preflight()]).unwrap();
        // Charging just the written bytes would allow a third pass. A failed
        // storage attempt in cycle 1 consumes a full reservation instead.
        let failed = &mut b.modules[3];
        failed.status = ModuleStatus::Failed;
        failed.metrics.clear();
        failed.context.clear();
        failed.error = Some("write error".into());
        assert_eq!(
            signed_replay(b.clone(), &[preflight()]).unwrap_err(),
            LogError::StorageBudget
        );

        // Cancellation can open a window without starting a module.
        b.run.state = RunState::Cancelled;
        b.modules.truncate(6);
        assert_eq!(
            signed_replay(b.clone(), &[preflight()]).unwrap_err(),
            LogError::StorageBudget
        );
        b.telemetry.cycle_windows.pop();
        signed_replay(b, &[preflight()]).unwrap();
    }

    #[test]
    fn a_run_completes_before_its_target_only_with_its_write_allowance_spent() {
        let mut b = endurance_bundle(2);
        // Three minutes leave time for another pass after these two.
        b.run.cycle_target_minutes = Some(3);
        b.run.stopped_because = Some(crate::bundle::WRITE_ALLOWANCE_SPENT.into());
        // Both passes returned what they did not write, so a third one fits
        // and the reason given for stopping is false.
        assert_eq!(
            signed_replay(b.clone(), &[preflight()]).unwrap_err(),
            LogError::StorageBudget
        );
        // A failed attempt keeps its whole reservation. Now it is true.
        let failed = &mut b.modules[3];
        failed.status = ModuleStatus::Failed;
        failed.metrics.clear();
        failed.context.clear();
        failed.error = Some("write error".into());
        signed_replay(b.clone(), &[preflight()]).unwrap();

        // Without the reason the same run stopped too soon.
        b.run.stopped_because = None;
        let (b, raw) = make_signed_stream(b, &[preflight()], |_| {});
        let outcome = crate::verify_offline(&b);
        assert_eq!(outcome.evidence.unwrap_err().field, "run.duration_ms");
        assert!(verify(&b, &raw).is_err());
    }

    #[test]
    fn endurance_estimates_follow_the_workload_for_default_and_custom_plans() {
        let mut full = endurance_bundle(2);
        full.run.profile = Profile::Endurance;
        full.run.cycle_target_minutes = Some(60);
        full.run.duration_ms = 2_400_000;
        // The custom fixture visits storage first. The named profile has
        // a fixed CPU, memory, storage order in every pass.
        full.run.modules.rotate_left(1);
        let (passes, remainder) = full.modules.as_chunks_mut::<3>();
        assert!(remainder.is_empty());
        for pass in passes {
            pass.rotate_left(1);
        }
        // 3600 / 64 rounds down to 56 passes.
        signed_replay(
            full,
            &[PreflightCompleted {
                estimated_duration_s: 56 * 64,
                estimated_write_volume_bytes: (56 * 5312) << 20,
                ..preflight()
            }],
        )
        .unwrap();

        let mut storage = endurance_bundle(2);
        storage.run.modules.truncate(1);
        storage
            .modules
            .retain(|m| m.module.id.as_str() == "storage.mixed");
        // The storage-only two-minute plan forecasts eight 14 s passes.
        signed_replay(
            storage,
            &[PreflightCompleted {
                estimated_duration_s: 8 * 14,
                estimated_write_volume_bytes: (8 * 5312) << 20,
                ..preflight()
            }],
        )
        .unwrap();
    }

    #[test]
    fn even_cpu_only_runs_need_prior_admission() {
        use darcbench_protocol::events::{PreflightFinding, Severity};
        let mut b = endurance_bundle(2);
        b.modules.retain(|m| m.module.id.as_str() == "cpu.mixed");
        b.run.modules.retain(|m| m.id.as_str() == "cpu.mixed");
        signed_replay(b.clone(), &[preflight()]).unwrap();
        let mut blocking = preflight();
        blocking.findings.push(PreflightFinding {
            check: "memory.allocation".into(),
            message: "insufficient memory".into(),
            severity: Severity::Error,
            blocking: true,
        });
        for checks in [
            vec![],
            vec![preflight(), preflight()],
            vec![PreflightCompleted {
                passed: false,
                ..preflight()
            }],
            vec![blocking],
        ] {
            assert!(signed_replay(b.clone(), &checks).is_err(), "{checks:?}");
        }
        for index in [1, 2] {
            assert!(signed_replay_with(b.clone(), &[preflight()], |events| {
                events.swap(index, index + 1);
            })
            .is_err());
        }
    }

    #[test]
    fn failed_or_cancelled_attempts_cannot_restart_after_a_stop() {
        let mut b = endurance_bundle(2);
        let first = &mut b.modules[0];
        first.status = ModuleStatus::Failed;
        first.error = Some("unavailable".into());
        first.metrics.clear();
        first.context.clear();
        // One failed storage pass costs its full allowance, leaving one.
        signed_replay(b.clone(), &[preflight()]).unwrap();
        let fatal = |events: &mut Vec<(u64, Event)>| {
            let (_, Event::ModuleFailed(error)) = events
                .iter_mut()
                .find(|(_, e)| matches!(e, Event::ModuleFailed(_)))
                .unwrap()
            else {
                unreachable!()
            };
            error.fatal = true;
        };
        assert!(signed_replay_with(b.clone(), &[preflight()], fatal).is_err());
        b.modules[0].status = ModuleStatus::Cancelled;
        b.modules[0].error = None;
        b.run.state = RunState::Cancelled;
        assert!(signed_replay(b.clone(), &[preflight()]).is_err());
        b.modules.truncate(1);
        b.telemetry.cycle_windows.truncate(1);
        signed_replay(b.clone(), &[preflight()]).unwrap();
        b.modules[0].status = ModuleStatus::Failed;
        b.modules[0].error = Some("failed".into());
        b.run.state = RunState::Failed;
        signed_replay_with(b, &[preflight()], fatal).unwrap();
    }

    #[test]
    fn a_long_gap_before_the_second_completion_can_rule_out_a_third_cycle() {
        let mut b = endurance_bundle(3);
        b.modules.retain(|m| m.module.id.as_str() == "cpu.mixed");
        b.run.modules.retain(|m| m.id.as_str() == "cpu.mixed");
        b.run.cycle_target_minutes = Some(2);
        b.run.duration_ms = 120_000;
        let replay = |end: u64, before: usize| {
            signed_replay_with(b.clone(), &[preflight()], |events| {
                let second_end = events
                    .iter()
                    .filter(|(_, e)| matches!(e, Event::ModuleCompleted(_)))
                    .nth(1)
                    .unwrap()
                    .0;
                let mut queued = 0;
                for (ms, event) in events {
                    if matches!(event, Event::ModuleQueued(_)) {
                        queued += 1;
                    }
                    if queued >= before && !matches!(event, Event::ScoreFinal(_)) {
                        *ms += end - second_end;
                    }
                }
            })
            .map(|_| ())
        };
        // The cycle clock starts before the first queue. Delays after
        // admission of cycle three do not change the earlier forecast.
        replay(86_084, 1).unwrap();
        replay(86_084, 3).unwrap();
        replay(80_000, 2).unwrap();
        assert_eq!(replay(86_084, 2), Err(LogError::Attempts));
        assert_eq!(replay(80_001, 2), Err(LogError::Attempts));
    }

    #[test]
    fn setup_time_cannot_complete_an_endurance_run() {
        let mut b = endurance_bundle(2);
        b.modules.retain(|m| m.module.id.as_str() == "cpu.mixed");
        b.run.modules.retain(|m| m.id.as_str() == "cpu.mixed");
        b.run.duration_ms = 120_000;
        let setup = |offset| {
            signed_replay_with(b.clone(), &[preflight()], |events| {
                for (time, e) in events.iter_mut().skip(2) {
                    if !matches!(e, Event::ScoreFinal(_)) {
                        *time += offset;
                    }
                }
            })
        };
        setup(40_000).unwrap();
        assert!(setup(40_001).is_err());
    }

    #[test]
    fn a_single_storage_pass_needs_its_fixture_write_budget_and_warning() {
        use crate::evidence::io_tests::{quantile_fixture, quick_bundle};
        let b = quick_bundle(quantile_fixture(100));
        let mut check = preflight();
        check.estimated_write_volume_bytes /= 2;
        signed_replay(b.clone(), &[check.clone()]).unwrap();
        for (footprint, volume) in [(0, 0), (511, 5311), (513, 5313), (512, 5311), (512, 5313)] {
            let mut wrong = check.clone();
            wrong.estimated_bytes_written = footprint << 20;
            wrong.estimated_write_volume_bytes = volume << 20;
            assert_eq!(
                signed_replay(b.clone(), &[wrong]).map(|_| ()),
                Err(LogError::StorageBudget)
            );
        }
        let warning = check.findings[0].clone();
        for findings in [
            vec![],
            vec![warning.clone(), warning.clone()],
            vec![PreflightFinding {
                severity: Severity::Info,
                ..warning
            }],
        ] {
            check.findings = findings;
            assert_eq!(
                signed_replay(b.clone(), &[check.clone()]).map(|_| ()),
                Err(LogError::StorageBudget)
            );
        }
    }

    #[test]
    fn storage_reservations_use_the_underlying_schedule_before_any_attempt() {
        use crate::evidence::io_tests::{quantile_fixture, quick_bundle};
        let mut b = quick_bundle(quantile_fixture(100));
        b.run.state = RunState::Cancelled;
        b.modules.clear();
        for (profile, rewrites) in [
            (Profile::Quick, 4800),
            (Profile::Standard, 9900),
            (Profile::WebOnly, 9900),
            (Profile::Deep, 24000),
        ] {
            b.run.workload_profile = Some(profile);
            let mut check = preflight();
            check.estimated_write_volume_bytes = (512 + rewrites) << 20;
            signed_replay(b.clone(), &[check.clone()]).unwrap();
            check.estimated_write_volume_bytes -= 1;
            assert_eq!(
                signed_replay(b.clone(), &[check]).map(|_| ()),
                Err(LogError::StorageBudget)
            );
        }
        let mut check = preflight();
        check.estimated_bytes_written = u64::MAX;
        check.estimated_write_volume_bytes = u64::MAX;
        assert_eq!(
            check_storage_budget(&b, &check),
            Err(LogError::StorageBudget)
        );
    }

    #[test]
    fn other_writers_can_increase_the_storage_preview() {
        use crate::evidence::io_tests::{quantile_fixture, quick_bundle};
        let mut b = quick_bundle(quantile_fixture(100));
        b.run
            .modules
            .push(crate::evidence::contract_tests::fixture("php.runtime").module);
        let mut check = preflight();
        check.estimated_bytes_written += 64 << 10;
        check.estimated_write_volume_bytes = (5312 << 20) + (64 << 10);
        check_storage_budget(&b, &check).unwrap();
        check.estimated_write_volume_bytes -= 1;
        assert_eq!(
            check_storage_budget(&b, &check),
            Err(LogError::StorageBudget)
        );
        check.estimated_bytes_written = (512 << 20) - 1;
        assert_eq!(
            check_storage_budget(&b, &check),
            Err(LogError::StorageBudget)
        );
    }

    #[test]
    fn endurance_requires_one_matching_signed_preflight_for_storage() {
        let b = endurance_bundle(2);
        for checks in [
            vec![],
            vec![preflight(), preflight()],
            vec![PreflightCompleted {
                passed: false,
                ..preflight()
            }],
        ] {
            assert_eq!(
                signed_replay(b.clone(), &checks).unwrap_err(),
                LogError::Preflight
            );
        }
        for checks in [
            vec![PreflightCompleted {
                estimated_duration_s: 127,
                ..preflight()
            }],
            vec![PreflightCompleted {
                estimated_write_volume_bytes: u64::MAX,
                ..preflight()
            }],
            vec![PreflightCompleted {
                estimated_write_volume_bytes: preflight().estimated_write_volume_bytes * 2,
                ..preflight()
            }],
            vec![PreflightCompleted {
                estimated_bytes_written: 513 << 20,
                estimated_write_volume_bytes: (2 * (513 + 4800)) << 20,
                ..preflight()
            }],
        ] {
            assert_eq!(
                signed_replay(b.clone(), &checks).unwrap_err(),
                LogError::StorageBudget,
                "{checks:?}"
            );
        }
        let mut blocked = endurance_bundle(0);
        blocked.run.state = RunState::Failed;
        signed_replay(
            blocked,
            &[PreflightCompleted {
                passed: false,
                ..preflight()
            }],
        )
        .unwrap();
    }
}
