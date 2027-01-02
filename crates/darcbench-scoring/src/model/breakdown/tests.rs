#![allow(clippy::unwrap_used)]

use super::*;
use crate::model::tests::module_result_at;

fn at_ratio(name: &str, factor: f64) -> ModuleResult {
    let mut module = module_result_at(name, 1.0);
    for m in &mut module.metrics {
        m.value *= match m.direction {
            Direction::HigherIsBetter => factor,
            Direction::LowerIsBetter => 1.0 / factor,
        };
        m.summary.cv = Some(0.04);
    }
    module
}

fn near(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-8, "{actual} vs {expected}");
}

#[test]
fn reproduce_the_mean_from_each_metric_once_and_show_the_binding_cap() {
    let modules = [
        at_ratio("cpu.mixed", 2.0),
        at_ratio("storage.mixed", 0.01),
        at_ratio("memory.bandwidth", 2.0),
        at_ratio("network.transfer", 0.0001),
    ];
    for id in crate::KNOWN_MODELS {
        let m = ScoringModel::for_version(id).unwrap();
        let card = m.score_run(Profile::Custom, &modules);
        let d = m.breakdown(Profile::Custom, &modules).unwrap();
        assert_eq!(card.total, d.total);
        assert!(d.uncalibrated && !d.total_is_standard);
        let local = *id == crate::SCORING_MODEL_VERSION;
        let mut exponent = 0.0;
        let mut log_ratio = 0.0;
        let mut observations = 0;
        for group in &d.categories {
            let within: f64 = group.metrics.iter().map(|m| m.category_share).sum();
            near(within, 1.0);
            let mut last_key = "";
            for metric in &group.metrics {
                assert!(metric.key.as_str() > last_key);
                last_key = &metric.key;
                exponent += metric.mean_weight;
                log_ratio += metric.ratio.ln() * metric.mean_weight;
                if local && group.category == CategoryKey::Network {
                    assert_eq!(metric.mean_weight, 0.0);
                } else {
                    observations += 1;
                }
            }
        }
        near(exponent, 1.0);
        let initial = log_ratio.exp() * d.reference_anchor;
        near(d.before_stability.unwrap(), initial);
        near(d.uncapped_total.unwrap(), initial * 0.98);
        assert_eq!(observations, d.stability.cv_count);
        let cap = d.cap.unwrap();
        assert!(cap.applied);
        assert_eq!(
            cap.category,
            if local {
                CategoryKey::Storage
            } else {
                CategoryKey::Network
            }
        );
        near(d.total.unwrap(), if local { 40.0 } else { 0.4 });
    }
}

#[test]
fn never_invent_a_local_total_for_diagnostic_only_or_empty_input() {
    let m = ScoringModel::current();
    for modules in [vec![], vec![at_ratio("network.transfer", 5.0)]] {
        let d = m.breakdown(Profile::Custom, &modules).unwrap();
        assert!(d.total.is_none() && d.before_stability.is_none() && d.cap.is_none());
        assert_eq!(d.stability.cv_count, 0);
        assert_eq!(d.stability.median_cv, None);
        assert!(d.applications.iter().all(|app| app.score.is_none()));
    }
}

#[test]
fn detect_the_difference_between_no_observation_and_a_measured_default() {
    let mut cpu = at_ratio("cpu.mixed", 1.0);
    let m = ScoringModel::current();
    for cv in [None, Some(0.10)] {
        for metric in &mut cpu.metrics {
            metric.summary.cv = cv;
        }
        let d = m
            .breakdown(Profile::Quick, std::slice::from_ref(&cpu))
            .unwrap();
        assert_eq!(d.stability.median_cv, cv);
        near(d.stability.multiplier, 0.95);
        assert!(!d.cap.unwrap().applied);
    }
}

#[test]
fn expose_only_catalogue_keys_and_units_even_for_skipped_ratios() {
    let model = ScoringModel::current();
    let mut cpu = at_ratio("cpu.mixed", 1.0);
    let secret = "private\x1b[0m\n";
    cpu.metrics[0].value = 0.0;
    cpu.metrics[1].unit = secret.into();
    cpu.metrics[1].label = secret.into();
    cpu.metrics[2].key = secret.into();
    let d = model
        .breakdown(Profile::Custom, std::slice::from_ref(&cpu))
        .unwrap();
    assert_eq!(d.unreferenced, 2);
    assert_eq!(d.stability.cv_count, cpu.metrics.len() - 1);
    assert_eq!(d.stability.stability_only.len(), 1);
    assert_eq!(
        d.stability.stability_only[0].key,
        format!("cpu.mixed/{}", cpu.metrics[0].key)
    );
    assert!(!serde_json::to_string(&d).unwrap().contains("private"));
    cpu.metrics[0].direction = Direction::LowerIsBetter;
    assert!(model
        .breakdown(Profile::Custom, std::slice::from_ref(&cpu))
        .is_none());
    cpu.metrics[0].direction = Direction::HigherIsBetter;
    cpu.metrics[0].summary.cv = Some(f64::NAN);
    assert!(model.breakdown(Profile::Custom, &[cpu]).is_none());
}

#[test]
fn explain_withheld_applications_in_the_last_complete_cycle() {
    let model = ScoringModel::current();
    let mut modules: Vec<_> = Profile::Deep
        .module_ids_v1()
        .iter()
        .map(|id| at_ratio(id, 1.0))
        .collect();
    let d = model.breakdown(Profile::Deep, &modules).unwrap();
    assert_eq!(d.applications.len(), 5);
    assert!(d.total_is_standard);
    for app in d.applications {
        assert!(app.direct_modules);
        near(app.score.unwrap(), 1000.);
        near(
            app.inputs
                .iter()
                .map(|item| item.mean_weight.unwrap())
                .sum(),
            1.,
        );
    }
    let mut second = modules.clone();
    for m in &mut second {
        m.cycle = 1;
        if m.module.id.as_str() == "wordpress.site" {
            m.status = ModuleStatus::Degraded;
        }
    }
    modules.extend(second);
    let mut tail = at_ratio("cpu.mixed", 3.);
    tail.cycle = 2;
    modules.push(tail);
    let d = model.breakdown(Profile::Endurance, &modules).unwrap();
    assert_eq!(d.scored_cycle, 1);
    let app = d
        .applications
        .iter()
        .find(|a| a.key == CompositeKey::WordpressHosting)
        .unwrap();
    assert_eq!(app.score, None);
    assert!(app.inputs.iter().all(|item| item.mean_weight.is_none()));
    assert!(
        app.inputs
            .iter()
            .any(|item| item.source == "wordpress.site"
                && item.availability == Availability::Degraded)
    );
    assert!(d
        .categories
        .iter()
        .flat_map(|g| &g.metrics)
        .any(|m| m.degraded));
}
