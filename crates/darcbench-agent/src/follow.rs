//! Plain line-oriented run progress, for terminals that cannot take the
//! dashboard.
//!
//! This is the path taken when `darcbench run` is not a `--json` invocation but
//! also cannot draw [`crate::tui`]: output redirected to a file, a CI log, a
//! pipe, `--no-color`, `TERM=dumb`, or an explicit `--no-tui`. Before it
//! existed those invocations printed a header and then nothing until the run
//! finished, which on `endurance` is a job that looks hung for hours.
//!
//! # What it deliberately does not print
//!
//! Samples. A `deep` profile emits thousands of `module.sample` events and a
//! line each would bury the events that matter in a log somebody has to scroll.
//! Progress is instead folded and emitted at most once per module per quarter,
//! so the volume of output is a function of the module count and not of how
//! fast the machine under test happens to be.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Arc;

use darcbench_protocol::metrics::ModuleStatus;
use darcbench_protocol::{Event, ModuleId};

use crate::cli::Style;
use crate::runner::RunHandle;

/// Progress is announced when it crosses one of these fractions.
const STEPS: [f64; 4] = [0.25, 0.5, 0.75, 1.0];

/// Follows `handle` to completion, printing a line per meaningful transition.
pub(crate) async fn plain(handle: Arc<RunHandle>, style: &Style) -> io::Result<()> {
    // Output failure is a cancellation path. With panic=abort, println! can
    // terminate the process before the manager cleans up and signs the run.
    let mut out = io::stdout();
    // Subscribe before taking the backlog, for the same reason `tui::drive`
    // does: the other order has a window in which an event reaches nobody.
    let mut events = handle.subscribe();
    let backlog = handle.events_since(None).unwrap_or_default();

    let mut state = Progress::default();
    for envelope in &backlog {
        state.fold(&envelope.event, envelope.seq, style, &mut out)?;
    }

    // The handle itself owns a sender, so a terminal event already present
    // in the backlog may be the last notification we will ever receive.
    let done = handle.wait_for_terminal();
    tokio::pin!(done);
    while !state.terminal {
        let next = tokio::select! {
            biased;
            event = events.recv() => event,
            _ = &mut done => return Ok(()),
        };
        match next {
            Ok(envelope) => {
                state.fold(&envelope.event, envelope.seq, style, &mut out)?;
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                // Under lag the replay buffer is the only complete source. The
                // fold is idempotent by sequence number, so re-reading it
                // cannot double-print.
                for envelope in handle
                    .events_since(state.last_seq)
                    .or_else(|| handle.events_since(None))
                    .unwrap_or_default()
                {
                    state.fold(&envelope.event, envelope.seq, style, &mut out)?;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
    Ok(())
}

#[derive(Default)]
struct Progress {
    /// Highest quarter already announced, per module.
    announced: BTreeMap<ModuleId, usize>,
    last_seq: Option<u64>,
    terminal: bool,
}

impl Progress {
    fn fold(
        &mut self,
        event: &Event,
        seq: u64,
        style: &Style,
        out: &mut impl Write,
    ) -> io::Result<()> {
        if let Some(seen) = self.last_seq {
            if seq <= seen {
                return Ok(());
            }
            if seq > seen + 1 {
                // A lost module start could otherwise suppress all later
                // progress for the same module in a new Endurance cycle.
                self.announced.clear();
            }
        }
        self.last_seq = Some(seq);
        self.terminal |= event.is_stream_terminal();

        match event {
            Event::RunCreated(created) => {
                writeln!(
                    out,
                    "{} profile {}  ({} module(s), agent {})",
                    style.bold("DARCBench"),
                    created.profile,
                    created.modules.len(),
                    created.agent_version
                )?;
                writeln!(
                    out,
                    "{}",
                    style.yellow(
                        "Scoring model is uncalibrated development output; raw measurements are \
                         real."
                    )
                )?;
            }
            Event::PreflightCompleted(preflight) => {
                writeln!(
                    out,
                    "  preflight    {:?}  {}  ~{}s",
                    preflight.risk,
                    if preflight.passed {
                        style.green("passed")
                    } else {
                        style.red("BLOCKED")
                    },
                    preflight.estimated_duration_s
                )?;
                for finding in &preflight.findings {
                    use darcbench_protocol::events::Severity;
                    let label = match finding.severity {
                        _ if finding.blocking => style.red("blocked"),
                        Severity::Warning => style.yellow("warning"),
                        Severity::Error => style.red("error"),
                        Severity::Info => continue,
                    };
                    writeln!(out, "    {} {}", label, finding.message)?;
                }
            }
            Event::ModuleStarted(life) => {
                // Cleared, not left standing. `endurance` runs the same module
                // once per cycle, and `announced` is a high-water mark: after
                // cycle 0 reached 100% it sat at the last step, so every later
                // cycle restarting at 0% compared below it and printed nothing.
                // An hour-long run would have shown progress for its first
                // cycle and then gone quiet for the rest.
                self.announced.remove(&life.module.id);
                writeln!(
                    out,
                    "  {} {} ({}/{})",
                    style.cyan("start "),
                    life.module.id,
                    life.index + 1,
                    life.total
                )?;
            }
            Event::ModuleSample(sample) => {
                let reached = STEPS
                    .iter()
                    .filter(|step| sample.module_progress + f64::EPSILON >= **step)
                    .count();
                let announced = self.announced.entry(sample.module.clone()).or_insert(0);
                if reached > *announced {
                    *announced = reached;
                    // `saturating_sub(1)` because `reached` is a count, and the
                    // last entry of STEPS is the one just crossed.
                    let step = STEPS[reached.saturating_sub(1).min(STEPS.len() - 1)];
                    writeln!(
                        out,
                        "         {}  {:.0}%",
                        style.dim(sample.module.as_str()),
                        step * 100.0
                    )?;
                }
            }
            Event::ModuleWarning(warning) => {
                writeln!(
                    out,
                    "  {} {}: {}",
                    style.yellow("warn  "),
                    warning.module,
                    warning.warning.message
                )?;
            }
            Event::ModuleCompleted(completed) => {
                let result = &completed.result;
                let status = format!("{:?}", result.status).to_lowercase();
                writeln!(
                    out,
                    "  {} {} {} (cycle {}, {} metric(s))",
                    match result.status {
                        ModuleStatus::Completed => style.green("done  "),
                        ModuleStatus::Failed | ModuleStatus::Cancelled => style.red("done  "),
                        _ => style.yellow("done  "),
                    },
                    result.module.id,
                    status,
                    result.cycle,
                    result.metrics.len()
                )?;
            }
            Event::ModuleFailed(failed) => {
                writeln!(
                    out,
                    "  {} {}: {}",
                    style.red("failed"),
                    failed.module.id,
                    failed.error
                )?;
            }
            Event::RunCompleted(completed) => {
                writeln!(
                    out,
                    "  {} {:?}  verdict {:?}",
                    style.bold("finish"),
                    completed.state,
                    completed.verdict.state
                )?;
            }
            _ => {}
        }
        Ok(())
    }
}
#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    fn module() -> ModuleId {
        ModuleId::new("cpu.mixed").unwrap()
    }

    #[test]
    fn a_closed_progress_pipe_propagates_the_error_to_the_supervisor() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut progress = Progress::default();
        let style = Style::new(false);
        let error = progress
            .fold(&started(), 0, &style, &mut Closed)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(!progress.terminal);
        let mut bytes = Vec::new();
        progress.fold(&sample(0.25), 1, &style, &mut bytes).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap().trim(), "cpu.mixed  25%");
    }

    #[test]
    fn a_gap_resets_progress_after_a_missing_cycle_boundary() {
        let mut progress = Progress::default();
        let style = Style::new(false);
        progress
            .fold(&sample(1.0), 0, &style, &mut io::sink())
            .unwrap();
        progress
            .fold(&sample(0.25), 2, &style, &mut io::sink())
            .unwrap();
        assert_eq!(progress.announced.get(&module()), Some(&1));
    }

    #[test]
    fn a_terminal_backlog_does_not_need_another_event() {
        let mut progress = Progress::default();
        let style = Style::new(false);
        progress
            .fold(&started(), 0, &style, &mut io::sink())
            .unwrap();
        assert!(!progress.terminal);
        let event = Event::RunCompleted(darcbench_protocol::events::RunCompleted {
            state: darcbench_protocol::RunState::Completed,
            verdict: darcbench_protocol::Verdict {
                state: darcbench_protocol::ResultState::Local,
                reasons: vec![],
                validator_version: "test".into(),
            },
            duration_ms: 0,
            modules_completed: 0,
            modules_failed: 0,
            final_seq: 1,
        });
        progress.fold(&event, 1, &style, &mut io::sink()).unwrap();
        assert!(progress.terminal);
    }

    /// The whole point of the quarter-step gate: a module emitting thousands of
    /// samples must not emit thousands of lines.
    #[test]
    fn progress_is_announced_at_most_once_per_step() {
        let mut progress = Progress::default();
        let id = module();
        let mut announcements = 0;
        for rep in 0..=1000u32 {
            let fraction = f64::from(rep) / 1000.0;
            let reached = STEPS
                .iter()
                .filter(|step| fraction + f64::EPSILON >= **step)
                .count();
            let announced = progress.announced.entry(id.clone()).or_insert(0);
            if reached > *announced {
                *announced = reached;
                announcements += 1;
            }
        }
        assert_eq!(
            announcements,
            STEPS.len(),
            "1001 samples must produce {} lines, not 1001",
            STEPS.len()
        );
    }

    fn started() -> Event {
        Event::ModuleStarted(darcbench_protocol::events::ModuleLifecycle {
            module: darcbench_protocol::ModuleRef {
                id: module(),
                version: "1.0.0".into(),
            },
            index: 0,
            total: 1,
            phase: None,
        })
    }

    /// Regression: `announced` is a high-water mark, and `endurance` runs the
    /// same module once per cycle. Without clearing it when a module starts,
    /// cycle 0 left it at the final step and every later cycle - restarting at
    /// 0% - compared below it and printed nothing. A twelve-hour run would have
    /// reported progress for its first cycle and then gone silent.
    #[test]
    fn each_endurance_cycle_reports_its_own_progress() {
        let mut progress = Progress::default();
        let style = Style::new(false);
        let id = module();
        let mut seq = 0;

        for cycle in 0..3 {
            progress
                .fold(&started(), seq, &style, &mut io::sink())
                .unwrap();
            seq += 1;
            assert_eq!(
                progress.announced.get(&id).copied().unwrap_or(0),
                0,
                "cycle {cycle} must start from nothing announced"
            );

            // Real sample events, folded through the real path - the reset is
            // only worth testing against the code that reads it.
            for rep in 1..=20u32 {
                progress
                    .fold(&sample(f64::from(rep) / 20.0), seq, &style, &mut io::sink())
                    .unwrap();
                seq += 1;
            }
            assert_eq!(
                progress.announced.get(&id).copied().unwrap_or(0),
                STEPS.len(),
                "cycle {cycle} must announce every step of its own progress"
            );
        }
    }

    fn sample(module_progress: f64) -> Event {
        Event::ModuleSample(darcbench_protocol::events::ModuleSampleEvent {
            module: module(),
            metric_key: "crypto_sha256.single".into(),
            rep: 1,
            warmup: false,
            value: 1.0,
            unit: "MiB/s".into(),
            duration_ms: 1.0,
            module_progress,
        })
    }

    /// A replayed envelope must not print twice, because the backlog and the
    /// live subscription deliberately overlap.
    #[test]
    fn a_replayed_sequence_number_is_ignored() {
        let mut progress = Progress::default();
        let style = Style::new(false);
        let event = Event::ModuleStarted(darcbench_protocol::events::ModuleLifecycle {
            module: darcbench_protocol::ModuleRef {
                id: module(),
                version: "1.0.0".into(),
            },
            index: 0,
            total: 1,
            phase: None,
        });
        progress.fold(&event, 7, &style, &mut io::sink()).unwrap();
        assert_eq!(progress.last_seq, Some(7));
        // Older and equal sequence numbers are both already folded.
        progress.fold(&event, 7, &style, &mut io::sink()).unwrap();
        progress.fold(&event, 3, &style, &mut io::sink()).unwrap();
        assert_eq!(progress.last_seq, Some(7));
    }
}
