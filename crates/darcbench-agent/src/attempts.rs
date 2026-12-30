//! The event log and the final bundle both include all calibration timers.
//! Provisional scoring uses the metrics, and only storage reads its context
//! between cycles. Keep the many small CPU/RAM probe maps in typed form
//! until finalisation, without changing the object sent to live readers.

use std::collections::BTreeMap;

use darcbench_modules::{cpu_mixed, memory_bandwidth};
use darcbench_protocol::ModuleResult;
use serde_json::{Number, Value};

const PROBES: &str = "calibration_probes";

#[derive(Debug)]
struct Batch {
    iterations: u64,
    // Keep the original number type, including integer and fractional timers.
    elapsed_ms: Box<[Number]>,
}

impl Batch {
    fn expand(self) -> Value {
        Value::Object(
            [
                (
                    "elapsed_ms".to_owned(),
                    Value::from(self.elapsed_ms.into_vec()),
                ),
                ("iterations".to_owned(), Value::from(self.iterations)),
            ]
            .into_iter()
            .collect(),
        )
    }
}

#[derive(Debug)]
struct Probes(BTreeMap<String, Vec<Batch>>);

impl Probes {
    fn read(result: &ModuleResult) -> Option<Self> {
        if !matches!(
            result.module.id.as_str(),
            cpu_mixed::MODULE_ID | memory_bandwidth::MODULE_ID
        ) {
            return None;
        }
        // Do not coerce unknown or future fields, tuple-like arrays, or
        // floating-point iteration counts into a different JSON shape.
        let data = result.context.get(PROBES)?.as_object()?;
        if data.is_empty() {
            return None;
        }
        let mut traces = BTreeMap::new();
        for (key, values) in data {
            let batches = values.as_array()?;
            let mut trace = Vec::with_capacity(batches.len());
            for value in batches {
                let batch = value.as_object()?;
                let elapsed = batch.get("elapsed_ms")?.as_array()?;
                if batch.len() != 2 || !(1..=3).contains(&elapsed.len()) {
                    return None;
                }
                trace.push(Batch {
                    iterations: batch.get("iterations")?.as_u64()?,
                    elapsed_ms: elapsed
                        .iter()
                        .map(|n| n.as_number().cloned())
                        .collect::<Option<_>>()?,
                });
            }
            traces.insert(key.clone(), trace);
        }
        Some(Self(traces))
    }

    fn restore_bytes(&self) -> u64 {
        // Allow a KiB per small object for its B-tree node, keys, timer
        // array and allocation overhead, plus one per metric and one root.
        self.0.values().fold(1024u64, |bytes, batches| {
            bytes
                .saturating_add(1024)
                .saturating_add((batches.len() as u64).saturating_mul(1024))
        })
    }

    fn expand(self) -> Value {
        let map = self
            .0
            .into_iter()
            .map(|(key, batches)| {
                let items = batches.into_iter().map(Batch::expand).collect();
                (key, Value::Array(items))
            })
            .collect();
        Value::Object(map)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Attempts {
    ordered: Vec<ModuleResult>,
    probes: Vec<(usize, Probes)>,
    restore_bytes: u64,
}

impl Attempts {
    pub(crate) fn push_incomplete(&mut self, result: ModuleResult) {
        self.ordered.push(result);
    }

    /// Store only the scoring view for repeated runs. Return the full result
    /// for module.completed. The attempt list stays append-only.
    pub(crate) fn completed(&mut self, mut result: ModuleResult, cycling: bool) -> ModuleResult {
        if let Some(probes) = cycling.then(|| Probes::read(&result)).flatten() {
            self.restore_bytes = self.restore_bytes.saturating_add(probes.restore_bytes());
            self.probes.push((self.ordered.len(), probes));
            let original = result.context[PROBES].take();
            self.ordered.push(result.clone());
            result.context[PROBES] = original;
        } else {
            self.ordered.push(result.clone());
        }
        result
    }

    pub(crate) fn scoring_view(&self) -> &[ModuleResult] {
        &self.ordered
    }

    pub(crate) fn restore_bytes(&self) -> u64 {
        self.restore_bytes
    }

    pub(crate) fn into_results(mut self) -> Vec<ModuleResult> {
        for (index, probes) in self.probes {
            self.ordered[index].context[PROBES] = probes.expand();
        }
        self.ordered
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use darcbench_protocol::{metrics::ModuleStatus, ModuleId, ModuleRef, Timestamp};
    use serde_json::json;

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
    fn restores_exact_events_after_mixed_attempts_and_a_cancellation() {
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
                    assert!(history.scoring_view().last().unwrap().context[PROBES].is_null());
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
    fn unfamiliar_contexts_and_single_pass_results_are_left_alone() {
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
}
