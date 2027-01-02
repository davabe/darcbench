//! Keep full module results available for both live events and scoring.
//! Compact calibration storage stays in place through finalisation. Reserve
//! the same space as before for readers that request all probe objects.

use darcbench_modules::{cpu_mixed, memory_bandwidth};
use darcbench_protocol::ModuleResult;

#[derive(Debug, Default)]
pub(crate) struct Attempts {
    ordered: Vec<ModuleResult>,
    restore_bytes: u64,
}

impl Attempts {
    pub(crate) fn push_incomplete(&mut self, result: ModuleResult) {
        self.ordered.push(result);
    }

    pub(crate) fn completed(&mut self, mut result: ModuleResult, cycling: bool) -> ModuleResult {
        if cycling
            && matches!(
                result.module.id.as_str(),
                cpu_mixed::MODULE_ID | memory_bandwidth::MODULE_ID
            )
        {
            result.share_repeated_context(&mut self.ordered);
            if let Some((metrics, batches)) = result.context.calibration_size() {
                // One KiB per timer object and per metric, including the root.
                let objects = 1_u64
                    .saturating_add(metrics as u64)
                    .saturating_add(batches as u64);
                self.restore_bytes = self
                    .restore_bytes
                    .saturating_add(objects.saturating_mul(1024));
            }
        }
        self.ordered.push(result.clone());
        result
    }

    pub(crate) fn scoring_view(&self) -> &[ModuleResult] {
        &self.ordered
    }

    pub(crate) fn restore_bytes(&self) -> u64 {
        self.restore_bytes
    }

    pub(crate) fn into_results(self) -> Vec<ModuleResult> {
        self.ordered
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use darcbench_protocol::{metrics::ModuleStatus, ModuleId, ModuleRef, Timestamp};
    use serde_json::{json, Value};

    const PROBES: &str = "calibration_probes";

    fn attempt(id: &str, cycle: u32, data: Value) -> ModuleResult {
        let now = Timestamp::now();
        ModuleResult {
            module: ModuleRef {
                id: ModuleId::new(id).unwrap(),
                version: "4.0.0".into(),
            },
            status: ModuleStatus::Completed,
            cycle,
            started_at: now,
            finished_at: now,
            duration_ms: 12.75,
            metrics: vec![],
            warnings: vec![],
            error: None,
            context: [(PROBES.to_owned(), data), ("threads".to_owned(), json!(8))]
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn preserves_exact_events_after_mixed_attempts_and_a_cancellation() {
        let data = json!({
            "first":[{"iterations":1,"elapsed_ms":[0.503]},
                     {"iterations":16,"elapsed_ms":[12.012, 9.50, 11.6]}],
            "second":[{"iterations":u64::MAX,"elapsed_ms":[-0.0,2]}]
        });
        let mut history = Attempts::default();
        let mut expected = vec![];
        for cycle in 0..50 {
            for id in [cpu_mixed::MODULE_ID, memory_bandwidth::MODULE_ID] {
                let mut result = attempt(id, cycle, data.clone());
                if cycle == 49 {
                    result.status = ModuleStatus::Cancelled;
                    history.push_incomplete(result.clone());
                } else {
                    if cycle % 2 == 1 {
                        result.status = ModuleStatus::Degraded;
                    }
                    let event = history.completed(result.clone(), true);
                    assert_eq!(
                        serde_json::to_vec(&result).unwrap(),
                        serde_json::to_vec(&event).unwrap()
                    );
                    assert_eq!(
                        history
                            .scoring_view()
                            .last()
                            .unwrap()
                            .context
                            .calibration_size(),
                        Some((2, 3))
                    );
                }
                expected.push(result);
            }
        }
        assert_eq!(history.restore_bytes(), 98 * 6 * 1024);
        let restored = history.into_results();
        assert_eq!(
            serde_json::to_vec(&expected).unwrap(),
            serde_json::to_vec(&restored).unwrap()
        );
        assert_eq!(
            darcbench_report::canonical_json(&expected).unwrap(),
            darcbench_report::canonical_json(&restored).unwrap()
        );
    }

    #[test]
    fn provisional_scores_match_the_full_result_for_all_models() {
        use darcbench_protocol::Profile;
        use darcbench_scoring::{ProvisionalScores, ScoringModel, KNOWN_MODELS};
        let input: darcbench_report::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json"
        ))
        .unwrap();
        let mut template = input
            .modules
            .into_iter()
            .find(|r| r.module.id.as_str() == cpu_mixed::MODULE_ID)
            .unwrap();
        template.context.insert(
            PROBES.to_owned(),
            json!({"a":[{"iterations":1,"elapsed_ms":[1.2]}]}),
        );
        for version in KNOWN_MODELS {
            let model = ScoringModel::for_version(version).unwrap();
            let mut history = Attempts::default();
            let mut full = Vec::new();
            let mut provisional = ProvisionalScores::default();
            for cycle in 0..6 {
                template.cycle = cycle;
                let event = history.completed(template.clone(), true);
                full.push(event);
                let expected = model.score_run(Profile::Endurance, &full).to_event(true);
                let actual = provisional
                    .event(&model, Profile::Endurance, history.scoring_view())
                    .unwrap();
                assert_eq!(actual, expected);
            }
            assert_eq!(history.into_results(), full);
        }
    }

    #[test]
    fn unfamiliar_contexts_and_single_pass_results_do_not_reserve_extra_space() {
        let valid = json!({"a":[{"iterations":4, "elapsed_ms":[0.125]}]});
        for (id, cycling, value) in [
            ("storage.mixed", true, valid.clone()),
            ("cpu.mixed", true, json!({"a":[[1,[2.3]]]})),
            (
                "cpu.mixed",
                true,
                json!({"a":[{"iterations":1.0,"elapsed_ms":[1]}]}),
            ),
            ("memory.bandwidth", false, valid),
            (
                "cpu.mixed",
                true,
                json!({"a":[{"iterations":1,"elapsed_ms":[1.0],"future":true}]}),
            ),
            (
                "cpu.mixed",
                true,
                json!({"a":[{"iterations":1,"elapsed_ms":[1,2,3,4]}]}),
            ),
            (
                "cpu.mixed",
                true,
                json!({"a":[{"iterations":1,"elapsed_ms":null}]}),
            ),
        ] {
            let mut history = Attempts::default();
            let original = attempt(id, 0, value);
            let emitted = history.completed(original.clone(), cycling);
            assert_eq!(history.restore_bytes(), 0);
            assert_eq!(emitted, original);
            assert_eq!(history.scoring_view(), std::slice::from_ref(&original));
            assert_eq!(history.into_results(), vec![original]);
        }
    }

    #[test]
    fn repeated_plans_share_storage_only_across_adjacent_matching_results() {
        let mut history = Attempts::default();
        let next = |id, cycle| {
            let mut item = attempt(
                id,
                cycle,
                json!({"k":[{"iterations":1,"elapsed_ms":[-0.0]}]}),
            );
            item.context
                .insert("plan".into(), json!({"bytes": 8192, "nodes": [0,1]}));
            item
        };
        let mut original = Vec::new();
        for index in [0, 1, 2, 4, 5, 6] {
            for id in [cpu_mixed::MODULE_ID, memory_bandwidth::MODULE_ID] {
                let mut result = next(id, index);
                if index == 5 {
                    result.module.version = "different".into();
                }
                original.push(result.clone());
                let mut event = history.completed(result, true);
                event.context["plan"]["bytes"] = json!(0);
            }
        }
        let rows = history.scoring_view();
        let shared =
            |a: usize, b: usize| std::ptr::eq(&rows[a].context["plan"], &rows[b].context["plan"]);
        assert!(shared(0, 2) && shared(0, 4) && shared(1, 5));
        assert!(!shared(0, 1) && !shared(4, 6) && !shared(6, 8) && !shared(8, 10));
        assert_eq!(history.restore_bytes(), 12 * 3 * 1024);
        assert_eq!(
            serde_json::to_vec(rows).unwrap(),
            serde_json::to_vec(&original).unwrap()
        );
        assert_eq!(
            darcbench_report::canonical_json(&rows).unwrap(),
            darcbench_report::canonical_json(&original).unwrap()
        );
    }
}
