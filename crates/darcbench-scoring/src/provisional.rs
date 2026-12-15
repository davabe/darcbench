//! Project a score event from an append-only sequence of attempts.
//! The final card still uses the complete run, including retention.
use std::{collections::BTreeSet, ops::Range};

use darcbench_protocol::{
    events::ScoreEvent, metrics::ModuleStatus, ModuleId, ModuleResult, Profile,
};

use crate::ScoringModel;

/// Incremental form of [`crate::sustained::scoring_cycle`] for one run.
/// Retain indices into the caller's results and two sets bounded by the
/// number of module IDs. No samples or scores are cached.
#[derive(Default)]
pub struct ProvisionalScores {
    consumed: usize,
    cycle: u32,
    start: usize,
    first_end: usize,
    expected: BTreeSet<ModuleId>,
    present: BTreeSet<ModuleId>,
    latest: Option<Range<usize>>,
}

impl ProvisionalScores {
    /// Call after a successful attempt with the entire prefix, including
    /// any failures since the last update. Use a fresh instance per run.
    /// Attempts must be appended in cycle order and never edited in place.
    pub fn event(
        &mut self,
        model: &ScoringModel,
        profile: Profile,
        results: &[ModuleResult],
    ) -> Option<ScoreEvent> {
        if results.len() <= self.consumed
            || !matches!(
                results.last()?.status,
                ModuleStatus::Completed | ModuleStatus::Degraded
            )
        {
            return None;
        }
        for (i, m) in results.iter().enumerate().skip(self.consumed) {
            if m.cycle != self.cycle {
                if self.cycle.checked_add(1) != Some(m.cycle) {
                    return None;
                }
                self.cycle = m.cycle;
                self.start = i;
                self.present.clear();
            }
            if m.cycle == 0 {
                self.first_end = i + 1;
            }
            if matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded) {
                let id = &m.module.id;
                if self.expected.insert(id.clone()) {
                    // The first success of a recovering module invalidates
                    // every older cycle. None of them can contain that ID.
                    self.latest = None;
                }
                self.present.insert(id.clone());
                if self.present.len() == self.expected.len() {
                    self.latest = Some(self.start..i + 1);
                }
            }
        }
        self.consumed = results.len();
        // When no cycle covers the union, the model scores cycle zero.
        // The event omits retention, so its inputs fit in one cycle.
        let window = self.latest.clone().unwrap_or(0..self.first_end);
        Some(
            model
                .score_run(profile, results.get(window)?)
                .to_event(true),
        )
    }
}
