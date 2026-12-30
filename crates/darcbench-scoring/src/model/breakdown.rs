//! Explain the frozen model in terms of its actual inputs. These objects
//! never enter the score card, bundle, event stream or signing payload.

use super::{
    complete_modules, normalise, CategoryKey, CompositeKey, ScoreCard, ScoringModel,
    REFERENCE_ANCHOR,
};
use darcbench_protocol::{
    metrics::ModuleStatus, stats::weighted_geometric_mean, Direction, ModuleResult, Profile,
};
use serde::Serialize;
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScoreBreakdown {
    pub scoring_model: String,
    pub reference_profile: String,
    pub reference_anchor: f64,
    pub uncalibrated: bool,
    pub scored_cycle: u32,
    pub total_is_standard: bool,
    pub missing_required_categories: Vec<CategoryKey>,
    /// Measured values with no anchor or no usable ratio.
    pub unreferenced: usize,
    pub categories: Vec<CategoryBreakdown>,
    pub before_stability: Option<f64>,
    pub stability: Stability,
    pub uncapped_total: Option<f64>,
    pub cap: Option<WeakLink>,
    pub total: Option<f64>,
    pub applications: Vec<Application>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CategoryBreakdown {
    pub category: CategoryKey,
    pub score: f64,
    pub nominal_weight: f64,
    /// Zero for a diagnostic category, even if it has a category score.
    pub mean_weight: f64,
    pub metrics: Vec<ScoreInput>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScoreInput {
    pub key: String,
    pub value: f64,
    pub reference: f64,
    pub unit: Option<&'static str>,
    pub direction: Direction,
    pub ratio: f64,
    pub weight: f64,
    pub category_share: f64,
    /// Exponent in the geometric mean, before stability and capping.
    /// Final points cannot be decomposed into additive contributions.
    pub mean_weight: f64,
    pub cv: Option<f64>,
    pub degraded: bool,
    pub summary_only: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stability {
    pub cv_count: usize,
    /// Anchored CVs included in the median even without a usable ratio.
    pub stability_only: Vec<StabilityOnly>,
    /// Null selects the no-observation fallback. A measured 10% CV gives
    /// the same default multiplier but is a different observation.
    pub median_cv: Option<f64>,
    pub cv_ceiling: f64,
    pub penalty_span: f64,
    pub index: f64,
    pub multiplier: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WeakLink {
    pub category: CategoryKey,
    pub score: f64,
    pub factor: f64,
    pub limit: f64,
    pub applied: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Application {
    pub key: CompositeKey,
    pub direct_modules: bool,
    pub score: Option<f64>,
    pub inputs: Vec<ApplicationInput>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Ready,
    Missing,
    Degraded,
    Failed,
    Cancelled,
    Skipped,
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ApplicationInput {
    pub source: &'static str,
    pub weight: f64,
    /// No exponent when the application itself is withheld or its source
    /// is absent. Some historical applications accept partial coverage.
    pub mean_weight: Option<f64>,
    pub ratio: Option<f64>,
    pub availability: Availability,
}

// A module can supply free-form display strings. Return only catalogue
// units, even if an older source model recognises a more recent key.
fn public_unit(unit: &str) -> Option<&'static str> {
    [
        "IOPS", "MFLOP/s", "Mbit/s", "Melem/s", "MiB/s", "conn/s", "ms", "ns", "ops/s", "req/s",
        "s", "tx/s", "x",
    ]
    .into_iter()
    .find(|&u| u == unit)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StabilityOnly {
    pub key: String,
    pub category: CategoryKey,
    pub cv: f64,
    pub degraded: bool,
    pub summary_only: bool,
}

#[derive(Default)]
struct InputGroups {
    categories: BTreeMap<CategoryKey, Vec<ScoreInput>>,
    cv_count: usize,
    stability_only: Vec<StabilityOnly>,
}

impl ScoringModel {
    /// Recompute from measurements using this model. The caller verifies
    /// authenticity, measurement evidence and the original card separately.
    /// Suppress the view if it would require a contradictory direction or
    /// unrepresentable arithmetic. Do not use this projection as a verdict.
    pub fn breakdown(&self, profile: Profile, modules: &[ModuleResult]) -> Option<ScoreBreakdown> {
        let scored_cycle = crate::sustained::scoring_cycle(modules);
        let card = self.score_run(profile, modules);
        let InputGroups {
            mut categories,
            cv_count,
            stability_only,
        } = self.inputs(scored_cycle, modules)?;
        let mut groups = Vec::new();
        let mut contributing = Vec::new();
        let mut weakest: Option<WeakLink> = None;
        for group in &card.categories {
            let mut metrics = categories.remove(&group.key)?;
            let sum: f64 = metrics.iter().map(|m| m.weight).sum();
            if !sum.is_finite()
                || sum <= 0.0
                || !group.score.is_finite()
                || metrics.len() != group.metric_count
            {
                return None;
            }
            let mean_weight = card.mean_weight(group.key).unwrap_or(0.0);
            for m in &mut metrics {
                m.category_share = m.weight / sum;
                m.mean_weight = m.category_share * mean_weight;
            }
            metrics.sort_by(|a, b| a.key.cmp(&b.key));
            groups.push(CategoryBreakdown {
                category: group.key,
                score: group.score,
                nominal_weight: group.weight,
                mean_weight,
                metrics,
            });
            if group.weight > 0.0 {
                contributing.push((group.score / REFERENCE_ANCHOR, group.weight));
                if weakest.as_ref().is_none_or(|w| group.score < w.score) {
                    let limit = group.score * self.weak_link_cap_factor;
                    if !limit.is_finite() || limit <= 0.0 {
                        return None;
                    }
                    weakest = Some(WeakLink {
                        category: group.key,
                        score: group.score,
                        factor: self.weak_link_cap_factor,
                        limit,
                        applied: card.weak_link_applied,
                    });
                }
            }
        }
        let before_stability = weighted_geometric_mean(&contributing).map(|v| v * REFERENCE_ANCHOR);
        if !categories.is_empty()
            || [card.uncapped_total, card.total, card.median_cv]
                .into_iter()
                .flatten()
                .any(|v| !v.is_finite())
            || before_stability.is_some_and(|v| !v.is_finite())
            || before_stability.is_some() != card.total.is_some()
        {
            return None;
        }

        let applications = self.application_inputs(&card, scored_cycle, modules)?;
        Some(ScoreBreakdown {
            scoring_model: card.scoring_model,
            reference_profile: card.reference_profile,
            reference_anchor: REFERENCE_ANCHOR,
            uncalibrated: card.uncalibrated,
            scored_cycle,
            total_is_standard: card.total_is_standard,
            missing_required_categories: card.missing_required_categories,
            unreferenced: card.unreferenced_metrics.len(),
            categories: groups,
            before_stability,
            stability: Stability {
                cv_count,
                stability_only,
                median_cv: card.median_cv,
                cv_ceiling: self.cv_ceiling,
                penalty_span: self.stability_penalty_span,
                index: card.stability_index,
                multiplier: card.stability_multiplier,
            },
            uncapped_total: card.uncapped_total,
            cap: weakest,
            total: card.total,
            applications,
        })
    }

    fn inputs(&self, scored_cycle: u32, modules: &[ModuleResult]) -> Option<InputGroups> {
        let mut result = InputGroups::default();
        for m in modules.iter().filter(|m| {
            m.cycle == scored_cycle
                && matches!(m.status, ModuleStatus::Completed | ModuleStatus::Degraded)
        }) {
            for metric in &m.metrics {
                let key = format!("{}/{}", m.module.id.as_str(), metric.key);
                let Some(point) = self.reference.points.get(&key) else {
                    continue;
                };
                if metric.direction != point.direction
                    || metric.summary.cv.is_some_and(|v| !v.is_finite() || v < 0.0)
                {
                    return None;
                }
                // score_run collects an anchored CV before normalisation.
                let included_cv = metric
                    .summary
                    .cv
                    .filter(|_| self.includes_stability(point.category));
                if included_cv.is_some() {
                    result.cv_count += 1;
                }
                let Some(ratio) = normalise(metric.value, point.value, point.direction) else {
                    if let Some(cv) = included_cv {
                        result.stability_only.push(StabilityOnly {
                            key,
                            cv,
                            category: point.category,
                            degraded: m.status == ModuleStatus::Degraded,
                            summary_only: metric.samples.is_empty(),
                        });
                    }
                    continue;
                };
                result
                    .categories
                    .entry(point.category)
                    .or_default()
                    .push(ScoreInput {
                        key,
                        ratio,
                        direction: point.direction,
                        value: metric.value,
                        reference: point.value,
                        weight: point.weight,
                        unit: public_unit(&metric.unit),
                        category_share: 0.0,
                        mean_weight: 0.0,
                        degraded: m.status == ModuleStatus::Degraded,
                        summary_only: metric.samples.is_empty(),
                        cv: metric.summary.cv,
                    });
            }
        }

        result.stability_only.sort_by(|a, b| a.key.cmp(&b.key));
        Some(result)
    }

    fn application_inputs(
        &self,
        card: &ScoreCard,
        scored_cycle: u32,
        modules: &[ModuleResult],
    ) -> Option<Vec<Application>> {
        let direct = self.version == "dbs/0.3.0-dev";
        let complete = direct.then(|| complete_modules(modules, scored_cycle, &self.reference));
        let mut applications = Vec::new();
        for key in CompositeKey::ALL {
            let mut sources = Vec::new();
            if let Some(ref usable) = complete {
                for &(source, weight) in key.local_weights() {
                    let ratio = usable.get(source).copied();
                    let availability = if ratio.is_some() {
                        Availability::Ready
                    } else {
                        missing_reason(modules, scored_cycle, source)
                    };
                    sources.push(ApplicationInput {
                        source,
                        weight,
                        ratio,
                        availability,
                        mean_weight: None,
                    });
                }
            } else {
                for &(category, weight) in key.weights() {
                    let ratio = card
                        .category(category)
                        .map(|score| score / REFERENCE_ANCHOR);
                    sources.push(ApplicationInput {
                        source: category.key(),
                        weight,
                        ratio,
                        availability: if ratio.is_some() {
                            Availability::Ready
                        } else {
                            Availability::Missing
                        },
                        mean_weight: None,
                    });
                }
            }
            if sources
                .iter()
                .any(|s| s.ratio.is_some_and(|v| !v.is_finite() || v <= 0.0))
            {
                return None;
            }
            if sources.is_empty() {
                continue;
            }
            let score = card
                .composites
                .iter()
                .find(|c| c.key == key)
                .map(|c| c.score);
            if let Some(value) = score {
                let sum: f64 = sources
                    .iter()
                    .filter(|m| m.ratio.is_some())
                    .map(|m| m.weight)
                    .sum();
                if !value.is_finite() || sum <= 0.0 {
                    return None;
                }
                for source in &mut sources {
                    source.mean_weight = source.ratio.map(|_| source.weight / sum);
                }
            }
            applications.push(Application {
                key,
                score,
                direct_modules: direct,
                inputs: sources,
            });
        }

        Some(applications)
    }
}

fn missing_reason(modules: &[ModuleResult], cycle: u32, source: &str) -> Availability {
    let mut attempts = modules
        .iter()
        .filter(|m| m.cycle == cycle && m.module.id.as_str() == source);
    let Some(attempt) = attempts.next() else {
        return Availability::Missing;
    };
    if attempts.next().is_some() {
        return Availability::Incomplete;
    }
    match attempt.status {
        ModuleStatus::Completed => Availability::Incomplete,
        ModuleStatus::Degraded => Availability::Degraded,
        ModuleStatus::Failed => Availability::Failed,
        ModuleStatus::Skipped => Availability::Skipped,
        ModuleStatus::Cancelled => Availability::Cancelled,
    }
}
