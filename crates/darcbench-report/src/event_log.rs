//! Verify a local event stream against its signed bundle.
//!
//! A bundle commits to the ordered DCJ/1 envelopes through score.final.
//! The two following notifications contain information about the signed
//! result itself. They can be cross-checked but their clocks are unsigned.

use darcbench_inventory::TelemetrySnapshot;
use darcbench_protocol::events::{Envelope, Event, RunCompleted};
use darcbench_protocol::metrics::ModuleStatus;
use darcbench_protocol::Profile;
use sha2::{Digest, Sha256};

use crate::{bundle::COMPARABILITY_CONTEXT_KEY, Bundle, TelemetrySummary};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LogError {
    #[error("bundle signature is invalid")]
    Signature,
    #[error("invalid event at line {0}")]
    Event(usize),
    #[error("event count differs from the declared prefix and two notifications")]
    Count,
    #[error("event digest differs from the signed prefix")]
    Digest,
    #[error("the prefix does not finish with the signed score")]
    Score,
    #[error("inconsistent report or terminal notification")]
    Terminal,
    #[error("attempts differ from the signed module results")]
    Attempts,
    #[error("Endurance storage reservations disagree with the signed preflight")]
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

/// Verify the stream independently of the run's performance verdict. A
/// cancelled run, for example, can have a complete and authentic log.
pub fn verify(bundle: &Bundle, raw: &str) -> Result<VerifiedLog, LogError> {
    bundle.verify_signature().map_err(|_| LogError::Signature)?;
    let prefix = usize::try_from(bundle.run.event_count).map_err(|_| LogError::Count)?;
    let expected = prefix.checked_add(2).ok_or(LogError::Count)?;
    let mut digest = Sha256::new();
    let mut events = Vec::new();
    let mut samples = Vec::new();
    let mut previous = 0;
    for (i, line) in raw.lines().enumerate() {
        if i >= expected {
            return Err(LogError::Count);
        }
        let invalid = |_| LogError::Event(i + 1);
        // Hash every field on the wire before projecting into today's typed
        // event. Unknown or historically omitted fields matter to the digest.
        let value: serde_json::Value = serde_json::from_str(line).map_err(invalid)?;
        if i < prefix {
            digest.update(serde_json::to_vec(&value).map_err(invalid)?);
            digest.update(b"\n");
        }
        let event: Envelope = serde_json::from_value(value).map_err(invalid)?;
        if event.run_id != bundle.run.run_id
            || event.protocol != bundle.meta.protocol
            || event.seq != i as u64
            || event.mono_ms < previous
        {
            return Err(LogError::Event(i + 1));
        }
        previous = event.mono_ms;
        if let Event::ModuleTelemetry(_) = &event.event {
            // The wire format flattens all fields of a TelemetrySnapshot.
            samples.push(serde_json::from_str::<TelemetrySnapshot>(line).map_err(invalid)?);
        }
        events.push(event);
    }
    if events.len() != expected || prefix == 0 {
        return Err(LogError::Count);
    }
    if format!("sha256:{}", hex::encode(digest.finalize())) != bundle.run.events_digest {
        return Err(LogError::Digest);
    }
    let Event::ScoreFinal(score) = &events[prefix - 1].event else {
        return Err(LogError::Score);
    };
    if *score != bundle.scores.to_event(false) {
        return Err(LogError::Score);
    }
    let Event::ReportGenerated(report) = &events[prefix].event else {
        return Err(LogError::Terminal);
    };
    let Event::RunCompleted(end) = &events[prefix + 1].event else {
        return Err(LogError::Terminal);
    };
    if report.bundle_sha256 != bundle.digest().map_err(|_| LogError::Terminal)?
        || !matches_terminal(bundle, end, prefix + 1, events[prefix + 1].mono_ms)
    {
        return Err(LogError::Terminal);
    }
    if samples.len() != bundle.telemetry.samples || !bundle.telemetry_consistent() {
        return Err(LogError::Telemetry);
    }
    let current = bundle.run.workload_profile.is_some();
    if current {
        if report.formats != ["json", "html"]
            || report.bytes
                != serde_json::to_vec_pretty(bundle)
                    .map_err(|_| LogError::Terminal)?
                    .len() as u64
        {
            return Err(LogError::Terminal);
        }
        check_attempts(bundle, &events[..prefix])?;
        check_storage_budget(bundle, &events[..prefix])?;
        let mut summary = TelemetrySummary::from_samples(&samples);
        summary
            .cycle_windows
            .clone_from(&bundle.telemetry.cycle_windows);
        if summary != bundle.telemetry {
            return Err(LogError::Telemetry);
        }
        let diagnosis = crate::diagnosis::diagnose_cycles(
            bundle.scores.sustained.as_ref(),
            &bundle.modules,
            &samples,
            &summary.cycle_windows,
        );
        if diagnosis != bundle.sustained_diagnosis {
            return Err(LogError::Diagnosis);
        }
    }
    Ok(VerifiedLog {
        events,
        telemetry_recomputed: current,
    })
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

/// Check each attempt in one pass. Only sampler notifications, warnings
/// and heartbeats may race the agent's sequential lifecycle.
fn check_attempts(bundle: &Bundle, events: &[Envelope]) -> Result<(), LogError> {
    use Event::*;
    #[derive(Clone, Copy)]
    enum Stage {
        Idle,
        Queued,
        Preparing,
        Warmup,
        Measuring(usize),
    }

    if !matches!(events.first().map(|e| &e.event), Some(RunCreated(_))) {
        return Err(LogError::Attempts);
    }
    let width = bundle.run.modules.len();
    let mut completed = 0;
    let mut ticks = 0;
    let mut stage = Stage::Idle;
    for (index, event) in events.iter().enumerate() {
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
                index == 0
                    && info.profile == bundle.run.profile
                    && info.modules == bundle.run.modules
                    && info.environment_digest == bundle.run.environment_digest
                    && info.agent_version == bundle.meta.agent_version
                    && info.scoring_model == bundle.scores.scoring_model
            }
            ModuleQueued(info)
            | ModulePreparing(info)
            | ModuleWarmup(info)
            | ModuleStarted(info) => {
                stage = match (&event.event, stage) {
                    (ModuleQueued(_), Stage::Idle) => {
                        // There is one sampler. It pushes each point before
                        // emitting its event and only then starts another.
                        if window.is_some_and(|w| w.start > ticks + 1) {
                            return Err(LogError::Telemetry);
                        }
                        Stage::Queued
                    }
                    (ModulePreparing(_), Stage::Queued) => Stage::Preparing,
                    (ModuleWarmup(_), Stage::Preparing) => Stage::Warmup,
                    (ModuleStarted(_), Stage::Warmup) => Stage::Measuring(index),
                    _ => return Err(LogError::Attempts),
                };
                positioned(info)
            }
            ModuleSample(sample) => {
                // A failed or cancelled attempt may still have streamed a
                // partial series. Keep that evidence inside its own attempt.
                matches!(stage, Stage::Measuring(_))
                    && current.is_some_and(|r| r.module.id == sample.module)
                    && sample.value.is_finite()
                    && sample.value >= 0.0
                    && sample.duration_ms.is_finite()
                    && sample.duration_ms >= 0.0
                    && (0.0..=1.0).contains(&sample.module_progress)
            }
            ModuleCompleted(_) | ModuleFailed(_) | ModuleCancelled(_) => {
                let (Stage::Measuring(start), Some(result)) = (stage, current) else {
                    return Err(LogError::Attempts);
                };
                if window.is_some_and(|w| w.end < ticks) {
                    return Err(LogError::Telemetry);
                }
                // The attempt starts after module.started and finishes before
                // this envelope. Both envelope clocks truncate to whole ms.
                let elapsed = event.mono_ms - events[start].mono_ms;
                if !(0.0..=elapsed as f64 + 1.0).contains(&result.duration_ms) {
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
                            && crate::evidence::stream::matches_attempt(
                                result,
                                bundle.run.workload_profile.unwrap_or(bundle.run.profile),
                                &events[start + 1..index],
                            )
                    }
                    ModuleFailed(info) => {
                        result.module == info.module
                            && result.status == ModuleStatus::Failed
                            && result.error.as_ref() == Some(&info.error)
                    }
                    ModuleCancelled(info) => {
                        positioned(info) && result.status == ModuleStatus::Cancelled
                    }
                    _ => false,
                };
                completed += 1;
                stage = Stage::Idle;
                valid
            }
            ModuleTelemetry(_) => {
                ticks += 1;
                true
            }
            ScoreFinal(_) => index + 1 == events.len() && event.mono_ms <= bundle.run.duration_ms,
            RunCompleted(_) | ReportGenerated(_) | RunInvalidated(_) => false,
            _ => true,
        };
        if !matches {
            return Err(LogError::Attempts);
        }
    }
    if !matches!(stage, Stage::Idle) || completed != bundle.modules.len() {
        return Err(LogError::Attempts);
    }
    Ok(())
}

/// Storage v3 is the sole writer in the current Endurance catalogue. The
/// signed preflight records the fixture footprint once and the logical write
/// budget across all projected passes. A bundle alone lacks this prefix.
fn check_storage_budget(bundle: &Bundle, events: &[Envelope]) -> Result<(), LogError> {
    let windows = &bundle.telemetry.cycle_windows;
    let run = &bundle.run;
    if windows.is_empty() || run.workload_profile != Some(Profile::Endurance) {
        return Ok(());
    }
    let Some(storage) = run.modules.iter().find(|m| {
        m.id.as_str() == "storage.mixed" && matches!(m.version.as_str(), "3.0.0" | "3.1.0")
    }) else {
        return Ok(());
    };
    let mut checks = events.iter().filter_map(|e| match &e.event {
        Event::PreflightCompleted(p) => Some((e.seq, p)),
        _ => None,
    });
    let (seq, preflight) = checks.next().ok_or(LogError::StorageBudget)?;
    let fixture = preflight.estimated_bytes_written;
    if !preflight.passed
        || checks.next().is_some()
        || events
            .iter()
            .any(|e| e.seq < seq && matches!(e.event, Event::ModuleStarted(_)))
        || !crate::evidence::valid_storage_fixture(fixture)
    {
        return Err(LogError::StorageBudget);
    }

    // Five 120 MiB shares in each of eight phases. A forecast pays for
    // at least two passes. Only replay time estimates for known versions.
    let reserve = fixture + ((5 * 120 * 8) << 20);
    let mut remaining = preflight.estimated_write_volume_bytes;
    if !remaining.is_multiple_of(reserve) || remaining / reserve < 2 {
        return Err(LogError::StorageBudget);
    }
    let pass_seconds = run.modules.iter().try_fold(0_u64, |total, m| {
        let seconds = match (m.id.as_str(), m.version.as_str()) {
            // Each shape budgets eight 200 ms phases. Memory adds a
            // second per shape, storage adds fixture fill at 600 MiB/s.
            ("cpu.mixed", "1.1.1") => 16,
            ("memory.bandwidth", "3.0.0") => 34,
            ("storage.mixed", "3.0.0" | "3.1.0") => 13 + (fixture >> 20).div_ceil(600),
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
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::evidence::io_tests::endurance_bundle;
    use darcbench_protocol::{
        events::{
            ModuleCompletedEvent, ModuleFailedEvent, ModuleLifecycle, PreflightCompleted,
            ReportGenerated, RiskClass, RunCreated,
        },
        RunState,
    };
    use darcbench_scoring::ScoringModel;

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
            findings: vec![],
            estimated_duration_s: 128,
            estimated_bytes_written: 512 << 20,
            estimated_network_bytes: 0,
            estimated_peak_memory_bytes: 0,
            estimated_write_volume_bytes: (2 * (512 + 4800)) << 20,
        }
    }

    // Recompute the score, digest and signature after each mutation. This
    // leaves a self-consistent bundle even when the event budget is wrong.
    fn signed_replay(b: Bundle, checks: &[PreflightCompleted]) -> Result<VerifiedLog, LogError> {
        signed_replay_with(b, checks, |_| {})
    }

    fn signed_replay_with(
        mut b: Bundle,
        checks: &[PreflightCompleted],
        mutate: impl FnOnce(&mut Vec<(u64, Event)>),
    ) -> Result<VerifiedLog, LogError> {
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
            for metric in &m.metrics {
                if matches!(
                    metric.key.as_str(),
                    "latency_read_4k.p99" | "latency_write_4k.p99" | "latency.small_p99"
                ) {
                    continue;
                }
                for (rep, point) in metric.samples.iter().enumerate() {
                    events.push((
                        elapsed,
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
        let outcome = crate::verify_offline(&b);
        assert_eq!(outcome.signature_valid, Some(true));
        assert_eq!(outcome.recomputation_matched, Some(true), "{outcome:?}");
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
        verify(&b, &raw)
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
                events.insert(6, events[6].clone());
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(replay(|events| events.swap(6, 7)), Err(LogError::Attempts));
        assert_eq!(
            replay(|events| {
                let (_, sample) = events.remove(6);
                events.insert(2, (0, sample));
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
                if let Event::ModuleSample(sample) = &mut events[7].1 {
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
            signed_replay(b.clone(), &[]).unwrap();
            for last in [false, true] {
                let changed = signed_replay_with(b.clone(), &[], |events| {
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
    fn a_withheld_runtime_metric_does_not_erase_the_observations() {
        use crate::evidence::{contract_tests::fixture, io_tests::quick_bundle};
        let mut b = quick_bundle(fixture("php.runtime"));
        let log = signed_replay(b.clone(), &[]).unwrap();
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
            signed_replay(b.clone(), &[]).map(|_| ()),
            Err(LogError::Attempts)
        );
        signed_replay_with(b, &[], |events| {
            events.splice(5..5, original);
        })
        .unwrap();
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
        let replay = |module: &str| {
            signed_replay_with(b.clone(), &[preflight()], |events| {
                events.insert(
                    6,
                    (
                        0,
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
            })
            .map(|_| ())
        };
        replay("storage.mixed").unwrap();
        assert_eq!(replay("cpu.mixed"), Err(LogError::Attempts));
    }

    #[test]
    fn lifecycle_coordinates_and_elapsed_time_are_independent_of_the_final_score() {
        let replay = |mutate: fn(&mut Vec<(u64, Event)>)| {
            signed_replay_with(endurance_bundle(2), &[preflight()], mutate).map(|_| ())
        };
        replay(|_| {}).unwrap();
        assert_eq!(
            replay(|events| {
                if let Event::ModuleStarted(info) = &mut events[5].1 {
                    info.index = 1;
                }
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(
            replay(|events| {
                if let Event::ModuleWarmup(info) = &mut events[4].1 {
                    info.total += 1;
                }
            }),
            Err(LogError::Attempts)
        );
        assert_eq!(replay(|events| events.swap(2, 3)), Err(LogError::Attempts));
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
                events.splice(6..6, [tick(), tick()]);
            })
            .map(|_| ())
        };
        replay(0, 2).unwrap();
        replay(1, 2).unwrap();
        assert_eq!(replay(2, 2), Err(LogError::Telemetry));
        assert_eq!(replay(0, 1), Err(LogError::Telemetry));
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
    fn endurance_estimates_follow_the_workload_for_default_and_custom_plans() {
        let mut full = endurance_bundle(2);
        full.run.profile = Profile::Endurance;
        full.run.cycle_target_minutes = Some(60);
        // The custom fixture visits storage first. The named profile has
        // a fixed CPU, memory, storage order in every pass.
        full.run.modules.rotate_left(1);
        for pass in full.modules.chunks_exact_mut(3) {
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
    fn endurance_requires_one_matching_signed_preflight_for_storage() {
        let b = endurance_bundle(2);
        for checks in [
            vec![],
            vec![preflight(), preflight()],
            vec![PreflightCompleted {
                passed: false,
                ..preflight()
            }],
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
