//! A descriptive breakdown of the existing stability inputs, computed
//! on request. No extra term or evidence is added to the score card.

use std::collections::{BTreeMap, BTreeSet};

use darcbench_protocol::{metrics::ModuleStatus, ModuleResult};
use serde::Serialize;

use super::{median, CategoryKey, ScoringModel};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Variation {
    pub scored_cycle: u32,
    /// One vote per available CV, never a median of category medians.
    pub median_cv: Option<f64>,
    pub categories: Vec<CategoryVariation>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CategoryVariation {
    pub category: CategoryKey,
    pub included_in_stability: bool,
    /// Recognised metrics seen in any completed or degraded attempt.
    pub keys: Vec<String>,
    /// Counts and median refer only to the scorer's selected cycle.
    pub present: usize,
    pub with_cv: usize,
    pub median_cv: Option<f64>,
    /// Largest individual series CV from any cycle, including partial ones.
    pub peak: Option<PeakVariation>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PeakVariation {
    pub key: String,
    pub cycle: u32,
    pub cv: f64,
    pub degraded: bool,
    pub summary_only: bool,
}

#[derive(Default)]
struct Group<'a> {
    keys: BTreeSet<&'a str>,
    present: usize,
    cvs: Vec<f64>,
    peak: Option<PeakVariation>,
}

impl ScoringModel {
    /// Report within-series variation separately from changes in rates across
    /// cycles. The reference supplies each category and the accepted keys.
    /// Failed, cancelled and unrecognised measurements never enter either view.
    pub fn variation(&self, modules: &[ModuleResult]) -> Option<Variation> {
        let scored_cycle = crate::sustained::scoring_cycle(modules);
        // Index once to avoid allocating a joined name per metric per cycle.
        let anchors: BTreeMap<_, _> = self
            .reference
            .points
            .iter()
            .filter_map(|(key, point)| Some((key.split_once('/')?, (key.as_str(), point.category))))
            .collect();
        let mut groups = BTreeMap::<CategoryKey, Group<'_>>::new();
        let mut all = Vec::new();
        for module in modules {
            if !matches!(
                module.status,
                ModuleStatus::Completed | ModuleStatus::Degraded
            ) {
                continue;
            }
            for metric in &module.metrics {
                let Some(&(key, category)) =
                    anchors.get(&(module.module.id.as_str(), metric.key.as_str()))
                else {
                    continue;
                };
                let group = groups.entry(category).or_default();
                group.keys.insert(key);
                if module.cycle == scored_cycle {
                    group.present += 1;
                }
                let Some(cv) = metric.summary.cv else {
                    continue;
                };
                if !cv.is_finite() || cv < 0.0 {
                    return None;
                }
                if module.cycle == scored_cycle {
                    group.cvs.push(cv);
                    if self.includes_stability(category) {
                        all.push(cv);
                    }
                }
                // A tie belongs to the earliest cycle, then the first key.
                if group.peak.as_ref().is_none_or(|p| {
                    cv > p.cv || (cv == p.cv && (module.cycle, key) < (p.cycle, p.key.as_str()))
                }) {
                    group.peak = Some(PeakVariation {
                        key: key.to_owned(),
                        cycle: module.cycle,
                        cv,
                        degraded: module.status == ModuleStatus::Degraded,
                        summary_only: metric.samples.is_empty(),
                    });
                }
            }
        }
        if groups.is_empty() {
            return None;
        }
        let categories = groups
            .into_iter()
            .map(|(category, mut group)| CategoryVariation {
                category,
                included_in_stability: self.includes_stability(category),
                keys: group.keys.into_iter().map(str::to_owned).collect(),
                present: group.present,
                with_cv: group.cvs.len(),
                median_cv: median(&mut group.cvs),
                peak: group.peak,
            })
            .collect();
        Some(Variation {
            scored_cycle,
            median_cv: median(&mut all),
            categories,
        })
    }
}
