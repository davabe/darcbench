//! Keep only the recent observations needed for a saved-run display.
//! No part of the view leaves this module before the complete log passes.

use super::{Envelope, Event, LogError, TelemetryTimeline, VerifiedSummary};
use crate::AuthenticatedBundle;
use darcbench_protocol::events::PreflightCompleted;
use std::collections::VecDeque;
use std::io::BufRead;

/// A selection from a fully checked recording. The two windows are independent.
/// The preflight and the sampled agent peak cover the whole recording.
pub struct RecordingTail {
    pub summary: VerifiedSummary,
    pub timeline: Option<TelemetryTimeline>,
    pub preflight: Option<PreflightCompleted>,
    pub telemetry: VecDeque<Envelope>,
    pub milestones: VecDeque<Envelope>,
    pub agent_rss_peak: Option<u64>,
    pub agent_rss_missing: bool,
}

// Some individual events can be very large. Bound source bytes as well as
// entry counts, retaining a single oversize entry up to the verifier's limit.
#[derive(Default)]
struct Window {
    entries: VecDeque<(usize, Envelope)>,
    bytes: usize,
}

impl Window {
    fn push(&mut self, event: Envelope, bytes: usize, max_entries: usize, max_bytes: usize) {
        while self.entries.len() >= max_entries || self.bytes + bytes > max_bytes {
            let Some((removed, _)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= removed;
        }
        self.bytes += bytes;
        self.entries.push_back((bytes, event));
    }

    fn events(self) -> VecDeque<Envelope> {
        self.entries.into_iter().map(|(_, e)| e).collect()
    }
}

impl AuthenticatedBundle {
    /// Verify the whole log once. The dashboard reads measurements from the
    /// matching signed bundle and needs no historical sample frames.
    pub fn recording_tail(&self, reader: impl BufRead) -> Result<RecordingTail, LogError> {
        let mut telemetry = Window::default();
        let mut milestones = Window::default();
        let mut preflight = None;
        let mut agent_rss_peak = None;
        let mut agent_rss_missing = false;
        let (summary, timeline) = self.timeline_and_events(reader, None, |entry, line| {
            match &entry.event {
                Event::ModuleTelemetry(tick) => {
                    match tick.agent_rss_bytes {
                        Some(bytes) if bytes > 0 && bytes.is_multiple_of(1024) => {
                            agent_rss_peak = agent_rss_peak.max(Some(bytes));
                        }
                        _ => agent_rss_missing = true,
                    }
                    telemetry.push(entry, line.len(), 180, 1 << 20);
                    return;
                }
                Event::PreflightCompleted(check) => preflight = Some(check.clone()),
                Event::RunCreated(_)
                | Event::ModuleCompleted(_)
                | Event::ModuleWarning(_)
                | Event::ModuleFailed(_)
                | Event::ReportGenerated(_)
                | Event::RunCompleted(_) => {}
                _ => return,
            }
            milestones.push(entry, line.len(), 300, 8 << 20);
        })?;
        Ok(RecordingTail {
            summary,
            timeline,
            preflight,
            telemetry: telemetry.events(),
            milestones: milestones.events(),
            agent_rss_peak,
            agent_rss_missing,
        })
    }
}
