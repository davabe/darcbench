//! The first two inputs were exported from e614bed1d67f33d979c2171b608f39e9b5e30b25.
//! Version 0.3 pins its own policy while sharing the frozen 0.2 anchors.
//! Add a fixture for a new model. Preserve the old inputs.
#![allow(clippy::unwrap_used)]

use darcbench_protocol::{
    metrics::ModuleStatus, stats::summarize, Direction, Metric, ModuleId, ModuleRef, ModuleResult,
    Profile, Timestamp,
};
use darcbench_scoring::{model::CompositeKey, CategoryKey, ScoringModel, REFERENCE_ANCHOR};
use serde_json::{json, Value};

const FROZEN: [&str; 2] = [
    include_str!("fixtures/dbs-0.1.0-dev.json"),
    include_str!("fixtures/dbs-0.2.0-dev.json"),
];

fn frozen(input: &str) -> ScoringModel {
    serde_json::from_value(serde_json::from_str::<Value>(input).unwrap()["model"].take()).unwrap()
}

#[test]
fn published_parameters_and_anchors_are_immutable() {
    for (input, count) in FROZEN.into_iter().zip([85, 80]) {
        let expected: Value = serde_json::from_str(input).unwrap();
        let model = frozen(input);
        assert_eq!(model.reference.points.len(), count);
        assert_eq!(
            ScoringModel::for_version(&model.version).as_ref(),
            Some(&model)
        );
        let categories: Vec<_> = CategoryKey::ALL
            .into_iter()
            .map(|c| json!([c.key(), c.label(), c.standard_weight()]))
            .collect();
        let composites: Vec<_> = CompositeKey::ALL
            .into_iter()
            .map(|c| json!([c.key(), c.label(), c.weights()]))
            .collect();
        assert_eq!(expected["categories"], json!(categories));
        assert_eq!(expected["composites"], json!(composites));
        assert_eq!(expected["anchor"], REFERENCE_ANCHOR);
        assert_eq!(
            expected["required"],
            json!(CategoryKey::required_for_standard_total())
        );
    }
}

/// A synthetic arithmetic fixture. Two identical observations fix variance at zero.
/// It has no evidentiary value as a benchmark run.
fn at_reference(
    model: &ScoringModel,
    profile: Profile,
    change: impl Fn(&str) -> f64,
) -> Vec<ModuleResult> {
    let now = Timestamp::now();
    profile
        .module_ids_v1()
        .iter()
        .map(|id| {
            let mut metrics = vec![];
            for (full, point) in &model.reference.points {
                let (owner, key) = full.split_once('/').unwrap();
                if owner != *id {
                    continue;
                }
                let value = match point.direction {
                    Direction::HigherIsBetter => point.value * change(full),
                    Direction::LowerIsBetter => point.value / change(full),
                };
                metrics.push(Metric {
                    key: key.to_owned(),
                    label: key.to_owned(),
                    unit: "synthetic".into(),
                    direction: point.direction,
                    value,
                    summary: summarize(&[value, value]).unwrap(),
                    samples: vec![],
                    outliers: vec![],
                    measures_dispersion: false,
                    tail_quantile: false,
                });
            }
            ModuleResult {
                module: ModuleRef {
                    id: ModuleId::new(id).unwrap(),
                    version: "1.0.0".into(),
                },
                status: ModuleStatus::Completed,
                cycle: 0,
                started_at: now,
                finished_at: now,
                duration_ms: 0.,
                metrics,
                warnings: vec![],
                error: None,
                context: Default::default(),
            }
        })
        .collect()
}

#[test]
fn every_provisional_score_reproduces_the_full_prefix_in_all_models() {
    use darcbench_scoring::ProvisionalScores;

    for model in FROZEN
        .map(frozen)
        .into_iter()
        .chain([ScoringModel::current()])
    {
        let profile = Profile::Custom;
        let template: Vec<_> = (0..4)
            .flat_map(|cycle| {
                let factor = 1.0 + f64::from(cycle) / 10.0;
                at_reference(&model, Profile::Endurance, |_| factor)
                    .into_iter()
                    .take(2)
                    .map(move |mut m| {
                        m.cycle = cycle;
                        m
                    })
            })
            .collect();
        assert_eq!(template.len(), 8);
        // Every success mask for two modules across four passes. This
        // includes recovery, no complete pass, permanent failure and
        // later failures after multiple complete cycles.
        for mask in 0..256 {
            let mut live = ProvisionalScores::default();
            let mut attempts = Vec::new();
            for (index, mut result) in template.iter().cloned().enumerate() {
                let success = mask & (1 << index) != 0;
                if !success {
                    result.status = ModuleStatus::Failed;
                    result.metrics.clear();
                } else if index % 3 == 0 {
                    result.status = ModuleStatus::Degraded;
                }
                attempts.push(result);
                if success {
                    let expected = model.score_run(profile, &attempts).to_event(true);
                    let actual = live.event(&model, profile, &attempts).unwrap();
                    assert_eq!(actual, expected, "mask {mask}, prefix {}", index + 1);
                }
            }
        }
        let mut live = ProvisionalScores::default();
        assert!(live.event(&model, profile, &[]).is_none());
        assert!(live.event(&model, profile, &template[4..]).is_none());
        let mut cancelled = template.clone();
        cancelled[7].status = ModuleStatus::Cancelled;
        cancelled[7].metrics.clear();
        assert!(live.event(&model, profile, &cancelled[..7]).is_some());
        assert!(live.event(&model, profile, &cancelled[..7]).is_none());
        assert!(live.event(&model, profile, &cancelled).is_none());
    }
}

#[test]
fn observed_pgbench_percentiles_are_diagnostic_in_both_frozen_models() {
    for input in FROZEN {
        let model = ScoringModel::for_version(&frozen(input).version).unwrap();
        let mut modules = at_reference(&model, Profile::Deep, |_| 1.0);
        let mut expected = model.score_run(Profile::Deep, &modules);
        let db = modules
            .iter_mut()
            .find(|m| m.module.id.as_str() == "database.oltp")
            .unwrap();
        assert_eq!(db.metrics.len(), 6);
        db.module.version = "2.0.0".into();
        for phase in ["read", "write"] {
            for (quantile, value) in [(50, 0.001), (95, 100.0), (99, 10_000.0)] {
                let key = format!("{phase}.latency_p{quantile}");
                let mut metric = db.metric(&format!("{phase}.latency_mean")).unwrap().clone();
                metric.key = key.clone();
                metric.value = value;
                metric.summary = summarize(&[value]).unwrap();
                metric.tail_quantile = quantile != 50;
                db.metrics.push(metric);
                expected
                    .unreferenced_metrics
                    .push(format!("database.oltp/{key}"));
            }
        }
        assert_eq!(model.score_run(Profile::Deep, &modules), expected);
    }
}

#[test]
fn every_anchor_has_its_expected_local_effect_in_both_models() {
    for input in FROZEN {
        let reference = frozen(input);
        let model = ScoringModel::for_version(&reference.version).unwrap();
        let p = Profile::Deep;
        for (key, point) in &reference.reference.points {
            let modules = at_reference(&reference, p, |name| if name == key { 1.1 } else { 1.0 });
            let card = model.score_run(p, &modules);
            assert_eq!(card.categories.len(), 7);
            assert!(!card.weak_link_applied);
            assert_eq!(card.stability_multiplier, 1.0);
            let all: f64 = reference
                .reference
                .points
                .values()
                .filter(|other| other.category == point.category)
                .map(|other| other.weight)
                .sum();
            let ratio = 1.1_f64.powf(point.weight / all);
            let category = card.category(point.category).unwrap();
            let total = card.total.unwrap();
            assert!((category - 1000.0 * ratio).abs() < 1e-9, "{key}");
            assert!(
                (total - 1000.0 * ratio.powf(point.category.standard_weight())).abs() < 1e-9,
                "{key}"
            );
        }
    }
}

#[test]
fn mean_weights_renormalize_over_only_the_present_categories() {
    for input in FROZEN {
        let model = frozen(input);
        let empty = model.score_run(Profile::Quick, &[]);
        assert_eq!(empty.mean_weight(CategoryKey::Compute), None);
        for (profile, weight) in [
            (Profile::Quick, 0.58),
            (Profile::Standard, 0.84),
            (Profile::WebOnly, 0.18),
            (Profile::Deep, 1.0),
        ] {
            let modules = at_reference(&model, profile, |_| 1.0);
            let card = model.score_run(profile, &modules);
            let before = serde_json::to_vec(&card).unwrap();
            let mut sum = 0.0;
            for key in CategoryKey::ALL {
                if card.category(key).is_some() {
                    let fraction = card.mean_weight(key).unwrap();
                    assert!((fraction - key.standard_weight() / weight).abs() < 1e-12);
                    sum += fraction;
                } else {
                    assert_eq!(card.mean_weight(key), None);
                }
            }
            assert!((sum - 1.0).abs() < 1e-12);
            assert_eq!(serde_json::to_vec(&card).unwrap(), before);
        }
    }
}

#[test]
fn missing_variance_and_a_ten_percent_cv_have_the_same_factor_but_different_evidence() {
    for input in FROZEN {
        let model = frozen(input);
        let mut modules = at_reference(&model, Profile::Deep, |_| 1.0);
        modules.retain(|m| m.module.id.as_str() == "database.cache");
        for (cv, factor) in [
            (None, 0.95),
            (Some(0.), 1.),
            (Some(0.1), 0.95),
            (Some(0.25), 0.9),
        ] {
            for metric in &mut modules[0].metrics {
                metric.summary.cv = cv;
            }
            let card = model.score_run(Profile::Custom, &modules);
            assert_eq!(card.median_cv, cv);
            assert!((card.stability_multiplier - factor).abs() < 1e-12);
            assert!((card.total.unwrap() - 1000.0 * factor).abs() < 1e-9);
        }
    }
}

#[test]
fn sha_sensitivity_depends_on_category_coverage_and_efficiency_repeats_compute() {
    let model = frozen(FROZEN[1]);
    for (profile, weight) in [
        (Profile::Quick, 0.58),
        (Profile::Standard, 0.84),
        (Profile::Deep, 1.0),
    ] {
        let modules = at_reference(&model, profile, |key| {
            if key.starts_with("cpu.mixed/crypto_sha256.") {
                7.0
            } else {
                1.0
            }
        });
        let card = model.score_run(profile, &modules);
        let compute = card.category(CategoryKey::Compute).unwrap();
        assert!((card.efficiency_score.unwrap() - compute).abs() < 1e-9);
        assert!((compute - 1000.0 * 7_f64.powf(0.2)).abs() < 1e-9);
        assert!((card.total.unwrap() - 1000.0 * 7_f64.powf(0.2 * 0.26 / weight)).abs() < 1e-9);
        assert!((card.categories.iter().map(|c| c.weight).sum::<f64>() - weight).abs() < 1e-12);
    }
}

#[test]
fn one_extra_success_can_move_the_web_p99_past_two_slow_responses() {
    let p = Profile::Standard;
    let card = |model: &ScoringModel, n: usize| {
        // Preserve two 50 ms responses. Add a single fast response.
        let mut ms = vec![0.5; n - 2];
        ms.extend([50.0, 50.0]);
        let tail = ms[(99 * n).div_ceil(100) - 1];
        let modules = at_reference(model, p, |name| {
            if name == "web.static/latency.small_p99" {
                2.0 / tail
            } else {
                1.0
            }
        });
        // Hold the other anchors, including mean latency, fixed to isolate
        // the p99 contribution. This is a sensitivity calculation.
        model.score_run(p, &modules)
    };
    for (model, weight) in [(frozen(FROZEN[1]), 0.84), (ScoringModel::current(), 0.76)] {
        let (a, b) = (card(&model, 199), card(&model, 200));
        assert!(!a.weak_link_applied && !b.weak_link_applied);
        assert_eq!((a.stability_multiplier, b.stability_multiplier), (1.0, 1.0));
        let web = b.category(CategoryKey::Web).unwrap() / a.category(CategoryKey::Web).unwrap();
        let total = b.total.unwrap() / a.total.unwrap();
        assert!((web - 100_f64.powf(1.25 / 7.25)).abs() < 1e-12);
        assert!((total - web.powf(0.18 / weight)).abs() < 1e-12);
    }
}

#[test]
fn network_can_set_the_entire_cap_despite_its_small_nominal_weight() {
    let model = frozen(FROZEN[1]);
    for (factor, capped) in [(2.0_f64, false), (0.1, true)] {
        let modules = at_reference(&model, Profile::Standard, |key| {
            if key.starts_with("network.transfer/") {
                factor
            } else {
                1.0
            }
        });
        let card = model.score_run(Profile::Standard, &modules);
        assert!((card.uncapped_total.unwrap() - 1000.0 * factor.powf(0.08 / 0.84)).abs() < 1e-9);
        assert_eq!(card.weak_link_applied, capped);
        if capped {
            assert!((card.total.unwrap() - 400.0).abs() < 1e-9);
        }
    }
}

#[test]
fn local_policy_is_frozen_separately_from_the_anchors() {
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/dbs-0.3.0-dev.json")).unwrap();
    let model = ScoringModel::for_version(expected["version"].as_str().unwrap()).unwrap();
    let mut prior = frozen(FROZEN[1]);
    assert_eq!(expected["parameters_from"], prior.version);
    prior.version.clone_from(&model.version);
    assert_eq!(model, prior);
    assert_eq!(expected["anchor"], REFERENCE_ANCHOR);
    assert_eq!(
        expected["required"],
        json!(CategoryKey::required_for_standard_total())
    );
    let modules = at_reference(&model, Profile::Deep, |_| 1.);
    let card = model.score_run(Profile::Deep, &modules);
    let categories: Vec<_> = card
        .categories
        .iter()
        .map(|c| json!([c.key, c.label, c.weight]))
        .collect();
    let weights: Vec<_> = card
        .composites
        .iter()
        .map(|c| json!([c.key, c.label, c.key.local_weights()]))
        .collect();
    assert_eq!(expected["categories"], json!(categories));
    assert_eq!(expected["module_weights"], json!(weights));
}

#[test]
fn local_total_excludes_the_route_even_from_stability_balance_and_cap() {
    let model = ScoringModel::current();
    assert_eq!(model.version, "dbs/0.3.0-dev");
    for profile in [Profile::Standard, Profile::Deep] {
        let mut modules = at_reference(&model, profile, |_| 1.0);
        for m in &mut modules {
            for metric in &mut m.metrics {
                // A simple test using a median of mostly zeros would miss
                // network CVs accidentally changing the stability penalty.
                metric.summary.cv = None;
            }
        }
        let reference = model.score_run(profile, &modules);
        assert!(reference.total_is_standard);
        assert!(reference.efficiency_score.is_none());
        assert!((reference.total.unwrap() - 950.).abs() < 1e-9);
        let network = modules
            .iter_mut()
            .find(|m| m.module.id.as_str() == "network.transfer")
            .unwrap();
        for m in &mut network.metrics {
            m.value *= 0.01;
            m.summary.cv = Some(0.4);
        }
        let only_route = model.score_run(Profile::Custom, std::slice::from_ref(network));
        assert!(only_route.total.is_none() && only_route.balance_index.is_none());
        assert!(only_route.composites.is_empty());
        let slow = model.score_run(profile, &modules);
        assert!((slow.category(CategoryKey::Network).unwrap() - 10.).abs() < 1e-9);
        let event = slow.to_event(true);
        let row = event
            .categories
            .iter()
            .find(|c| c.key == "network")
            .unwrap();
        assert_eq!(row.weight, 0.);
        assert_eq!(row.label, "Network (diagnostic)");
        assert_eq!(slow.total, reference.total);
        assert_eq!(slow.uncapped_total, reference.uncapped_total);
        assert_eq!(slow.balance_index, reference.balance_index);
        assert_eq!(slow.composites, reference.composites);
        assert_eq!(slow.median_cv, None);
        assert!(!slow.weak_link_applied);
        modules.retain(|m| m.module.id.as_str() != "network.transfer");
        let partial = model.score_run(profile, &modules);
        assert_eq!(partial.total, reference.total);
        assert!(!partial.total_is_standard);
        assert_eq!(partial.missing_required_categories, [CategoryKey::Network]);
    }
}

#[test]
fn only_direct_complete_measurements_qualify_for_a_local_composite() {
    let model = ScoringModel::current();
    let p = Profile::Deep;
    let original = at_reference(&model, p, |_| 1.);
    let reference = model.score_run(p, &original);
    assert!(reference.total_is_standard);
    assert!(model
        .score_run(
            Profile::Quick,
            &at_reference(&model, Profile::Quick, |_| 1.)
        )
        .composites
        .is_empty());
    assert_eq!(
        reference
            .composites
            .iter()
            .map(|c| c.key)
            .collect::<Vec<_>>(),
        [
            CompositeKey::WordpressHosting,
            CompositeKey::DatabaseServer,
            CompositeKey::StaticMediaServer,
            CompositeKey::BuildServer,
            CompositeKey::GeneralPurposeVps,
        ]
    );
    for c in &reference.composites {
        assert_eq!(c.weight_coverage, 1.);
        assert!((c.score - 1000.).abs() < 1e-9);
        for &(id, _) in c.key.local_weights() {
            let i = original
                .iter()
                .position(|m| m.module.id.as_str() == id)
                .unwrap();
            let withheld = |modules: &[ModuleResult]| {
                let card = model.score_run(p, modules);
                assert!(!card.total_is_standard, "{id}");
                assert!(
                    !card.composites.iter().any(|x| x.key == c.key),
                    "{id} {:?}",
                    c.key
                );
            };
            for status in [
                ModuleStatus::Degraded,
                ModuleStatus::Failed,
                ModuleStatus::Skipped,
                ModuleStatus::Cancelled,
            ] {
                let mut modules = original.clone();
                modules[i].status = status;
                withheld(&modules);
            }
            let mut modules = original.clone();
            modules.remove(i);
            withheld(&modules);
            modules.push(original[i].clone());
            modules.push(original[i].clone());
            withheld(&modules);
            let mut modules = original.clone();
            modules[i].metrics.pop();
            withheld(&modules);
            let duplicate = modules[i].metrics[0].clone();
            modules[i].metrics.push(duplicate);
            withheld(&modules);
            let mut modules = original.clone();
            modules[i].metrics[0].value = 0.;
            withheld(&modules);
        }
    }
}

#[test]
fn wordpress_uses_its_own_stack_and_legacy_scores_remain_reproducible() {
    let wp = |model: &ScoringModel, change: &str, failed: bool| {
        let mut modules = at_reference(model, Profile::Deep, |key| {
            if key.starts_with(change) {
                0.1
            } else {
                1.
            }
        });
        if failed {
            let m = modules
                .iter_mut()
                .find(|m| m.module.id.as_str() == "wordpress.site")
                .unwrap();
            m.status = ModuleStatus::Failed;
            m.metrics.clear();
        }
        let card = model.score_run(Profile::Deep, &modules);
        let score = card
            .composites
            .iter()
            .find(|c| c.key == CompositeKey::WordpressHosting)
            .map(|c| c.score);
        (score, card.total_is_standard)
    };
    let model = ScoringModel::current();
    assert_eq!(wp(&model, "wordpress.site/", true), (None, false));
    assert!((wp(&model, "wordpress.site/", false).0.unwrap() - 281.83829312644536).abs() < 1e-9);
    for unrelated in [
        "node.runtime/",
        "web.static/",
        "php.runtime/",
        "database.oltp/",
        "database.cache/",
    ] {
        assert!((wp(&model, unrelated, false).0.unwrap() - 1000.).abs() < 1e-9);
    }
    for old in FROZEN.map(frozen) {
        let (score, standard) = wp(&old, "wordpress.site/", true);
        assert!((score.unwrap() - 1000.).abs() < 1e-9 && standard);
        assert!((wp(&old, "wordpress.site/", false).0.unwrap() - 874.3124580220737).abs() < 1e-9);
        assert!((wp(&old, "node.runtime/", false).0.unwrap() - 830.7004475455898).abs() < 1e-9);
    }
}
