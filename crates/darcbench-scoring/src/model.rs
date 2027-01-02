//! Aggregation: raw metrics -> normalised ratios -> module, facet, category,
//! composite and total scores.

use std::collections::BTreeMap;

use darcbench_protocol::events::{CategoryScore, ScoreEvent};
use darcbench_protocol::metrics::{ModuleStatus, WarningCode};
use darcbench_protocol::stats::{geometric_mean, weighted_geometric_mean};
use darcbench_protocol::{Direction, ModuleResult, Profile};
use serde::{Deserialize, Serialize};

use crate::reference::{provisional_reference, Facet, ReferenceProfile};
use crate::SCORING_MODEL_VERSION;

pub mod breakdown;
mod variation;
pub use variation::{CategoryVariation, PeakVariation, Variation};

/// Score assigned to DARC-REF-1 in every category and in the total.
///
/// 1000 was chosen over a larger anchor (Geekbench-style 2500, PassMark-style
/// five figures) because it makes the ratio legible without a lookup table: a
/// 2400 machine is 2.4x the reference, full stop. A large anchor implies a
/// precision this model does not have.
pub const REFERENCE_ANCHOR: f64 = 1000.0;

/// Top-level score categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategoryKey {
    Compute,
    Memory,
    Storage,
    Network,
    Web,
    Database,
    Deployment,
}

impl CategoryKey {
    pub const ALL: [CategoryKey; 7] = [
        Self::Compute,
        Self::Memory,
        Self::Storage,
        Self::Network,
        Self::Web,
        Self::Database,
        Self::Deployment,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::Memory => "memory",
            Self::Storage => "storage",
            Self::Network => "network",
            Self::Web => "web",
            Self::Database => "database",
            Self::Deployment => "deployment",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compute => "Compute Score",
            Self::Memory => "Memory Score",
            Self::Storage => "Storage Score",
            Self::Network => "Network Score",
            Self::Web => "Web Score",
            Self::Database => "Database Score",
            Self::Deployment => "Deployment Score",
        }
    }

    /// Original nominal weight used by the first two models. Use the
    /// recorded CategoryOutcome weight for a particular score card.
    pub fn standard_weight(self) -> f64 {
        match self {
            Self::Compute => 0.26,
            Self::Memory => 0.12,
            Self::Storage => 0.20,
            Self::Network => 0.08,
            Self::Web => 0.18,
            Self::Database => 0.12,
            Self::Deployment => 0.04,
        }
    }

    /// Minimum coverage of a Standard plan, including the network diagnostic.
    pub fn required_for_standard_total() -> [CategoryKey; 5] {
        [
            Self::Compute,
            Self::Memory,
            Self::Storage,
            Self::Network,
            Self::Web,
        ]
    }
}

/// A workload-oriented composite. Original models reuse category scores.
/// The local model requires a fixed list of completed modules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompositeKey {
    WordpressHosting,
    PhpCommerce,
    NodeNextjs,
    DatabaseServer,
    StaticMediaServer,
    BuildServer,
    GeneralPurposeVps,
}

impl CompositeKey {
    pub const ALL: [CompositeKey; 7] = [
        Self::WordpressHosting,
        Self::PhpCommerce,
        Self::NodeNextjs,
        Self::DatabaseServer,
        Self::StaticMediaServer,
        Self::BuildServer,
        Self::GeneralPurposeVps,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::WordpressHosting => "wordpress_hosting",
            Self::PhpCommerce => "php_commerce",
            Self::NodeNextjs => "node_nextjs",
            Self::DatabaseServer => "database_server",
            Self::StaticMediaServer => "static_media_server",
            Self::BuildServer => "build_server",
            Self::GeneralPurposeVps => "general_purpose_vps",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::WordpressHosting => "WordPress Hosting",
            Self::PhpCommerce => "PHP Commerce",
            Self::NodeNextjs => "Node / Next.js",
            Self::DatabaseServer => "Database Server",
            Self::StaticMediaServer => "Static / Media Server",
            Self::BuildServer => "Build Server",
            Self::GeneralPurposeVps => "General Purpose VPS",
        }
    }

    /// Frozen category weights for dbs/0.1.0-dev and dbs/0.2.0-dev.
    pub fn weights(self) -> &'static [(CategoryKey, f64)] {
        use CategoryKey as C;
        match self {
            Self::WordpressHosting => &[
                (C::Compute, 0.20),
                (C::Storage, 0.20),
                (C::Web, 0.30),
                (C::Database, 0.25),
                (C::Memory, 0.05),
            ],
            Self::PhpCommerce => &[
                (C::Compute, 0.25),
                (C::Storage, 0.15),
                (C::Web, 0.25),
                (C::Database, 0.30),
                (C::Memory, 0.05),
            ],
            Self::NodeNextjs => &[
                (C::Compute, 0.40),
                (C::Memory, 0.15),
                (C::Web, 0.30),
                (C::Storage, 0.10),
                (C::Deployment, 0.05),
            ],
            Self::DatabaseServer => &[
                (C::Storage, 0.35),
                (C::Database, 0.35),
                (C::Memory, 0.20),
                (C::Compute, 0.10),
            ],
            Self::StaticMediaServer => &[
                (C::Network, 0.40),
                (C::Storage, 0.30),
                (C::Web, 0.20),
                (C::Compute, 0.10),
            ],
            Self::BuildServer => &[
                (C::Compute, 0.45),
                (C::Storage, 0.25),
                (C::Memory, 0.20),
                (C::Deployment, 0.10),
            ],
            Self::GeneralPurposeVps => &[
                (C::Compute, 0.30),
                (C::Memory, 0.15),
                (C::Storage, 0.25),
                (C::Network, 0.15),
                (C::Web, 0.15),
            ],
        }
    }

    /// Required modules and relative weights in dbs/0.3.0-dev. Dropping the
    /// route from Static and VPS leaves their local weights in the same
    /// proportions. WordPress exercises its own PHP and MariaDB in one stack.
    pub fn local_weights(self) -> &'static [(&'static str, f64)] {
        match self {
            Self::WordpressHosting => &[
                ("cpu.mixed", 0.20),
                ("storage.mixed", 0.20),
                ("wordpress.site", 0.55),
                ("memory.bandwidth", 0.05),
            ],
            // Neither an e-commerce application nor Next.js is exercised.
            // The enum variants and earlier cards remain readable.
            Self::PhpCommerce | Self::NodeNextjs => &[],
            Self::DatabaseServer => &[
                ("storage.mixed", 0.35),
                // Preserve the original split of the database weight by
                // metric mass. Both engines must have completed.
                ("database.oltp", 0.35 * 5.75 / 11.75),
                ("database.cache", 0.35 * 6.00 / 11.75),
                ("memory.bandwidth", 0.20),
                ("cpu.mixed", 0.10),
            ],
            Self::StaticMediaServer => &[
                ("storage.mixed", 0.30),
                ("web.static", 0.20),
                ("cpu.mixed", 0.10),
            ],
            Self::BuildServer => &[
                ("cpu.mixed", 0.45),
                ("storage.mixed", 0.25),
                ("memory.bandwidth", 0.20),
                ("deployment.container", 0.10),
            ],
            Self::GeneralPurposeVps => &[
                ("cpu.mixed", 0.30),
                ("memory.bandwidth", 0.15),
                ("storage.mixed", 0.25),
                ("web.static", 0.15),
            ],
        }
    }
}

/// A configured, versioned scoring model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoringModel {
    pub version: String,
    pub reference: ReferenceProfile,
    /// Worst-case multiplicative penalty applied to the total for an unstable
    /// machine. 0.10 means a maximally unstable machine loses 10% of its total.
    pub stability_penalty_span: f64,
    /// Coefficient of variation at which the stability index reaches 0.
    pub cv_ceiling: f64,
    /// Weak-link cap factor: the total may not exceed this multiple of the
    /// weakest measured category. See [`apply_weak_link_cap`].
    pub weak_link_cap_factor: f64,
}

impl ScoringModel {
    /// The model implemented by this build.
    pub fn current() -> Self {
        Self {
            version: SCORING_MODEL_VERSION.to_string(),
            reference: provisional_reference(),
            stability_penalty_span: 0.10,
            cv_ceiling: 0.20,
            weak_link_cap_factor: 4.0,
        }
    }

    /// The model a bundle declares, when this build still implements it.
    ///
    /// Recomputing a score is the anti-tamper check, and it can only be done
    /// with the model that produced the score. A verifier that only implements
    /// the newest model cannot check anything published under an older one -
    /// so every bundle ever signed would become unverifiable the first time the
    /// model moved, which is the moment the evidence is most needed.
    ///
    /// `None` for a version this build does not know, and callers must keep
    /// treating that as fatal. The reason is unchanged: if an unrecognised
    /// model fell through to "not checked, therefore fine", any set of numbers
    /// could be made rankable by naming a model nobody implements. Knowing a
    /// model and declining to check it are different things, and only the
    /// second is dangerous.
    ///
    /// [`crate::KNOWN_MODELS`] lists every accepted version.
    pub fn for_version(version: &str) -> Option<Self> {
        match version {
            SCORING_MODEL_VERSION => Some(Self::current()),
            "dbs/0.2.0-dev" => Some(Self {
                version: version.to_string(),
                reference: crate::reference::reference_dbs_0_2_0_dev(),
                stability_penalty_span: 0.10,
                cv_ceiling: 0.20,
                weak_link_cap_factor: 4.0,
            }),
            "dbs/0.1.0-dev" => Some(Self {
                version: "dbs/0.1.0-dev".to_string(),
                reference: crate::reference::reference_dbs_0_1_0_dev(),
                stability_penalty_span: 0.10,
                cv_ceiling: 0.20,
                weak_link_cap_factor: 4.0,
            }),
            _ => None,
        }
    }

    fn includes_stability(&self, key: CategoryKey) -> bool {
        self.version != "dbs/0.3.0-dev" || key != CategoryKey::Network
    }

    /// Scores a run.
    ///
    /// Pure: identical inputs always yield identical outputs, which is what
    /// makes server-side score recomputation a usable anti-tamper check.
    pub fn score_run(&self, profile: Profile, modules: &[ModuleResult]) -> ScoreCard {
        // `(ratio, weight)` pairs bucketed as they are produced. The previous
        // shape - one flat list, then a filtering pass per category and per
        // facet - walked every metric nine times and kept a formatted key for
        // each one that nothing ever read.
        let mut by_category: BTreeMap<CategoryKey, Vec<(f64, f64)>> = BTreeMap::new();
        // Which workloads actually backed each category. A `BTreeSet` so the
        // published list is sorted and deduplicated without a second pass, and
        // so a module contributing eleven metrics counts once.
        let mut modules_by_category: BTreeMap<CategoryKey, std::collections::BTreeSet<&str>> =
            BTreeMap::new();
        let mut by_facet: BTreeMap<Facet, Vec<(f64, f64)>> = BTreeMap::new();
        let mut unreferenced: Vec<String> = Vec::new();
        let mut cvs: Vec<f64> = Vec::new();
        let mut instability_flags = 0usize;
        // Bind the change to the published model ID. The release number of
        // the verifier must never select a policy for historical evidence.
        let local = self.version == "dbs/0.3.0-dev";

        // A cycling profile is scored from its **last complete cycle**, and the
        // decline is published separately as retention. Averaging a machine's
        // burst throughput together with its post-throttling throughput
        // produces a number that describes neither of them, and the one an
        // operator has to live with is the second. For every other profile
        // there is exactly one cycle and this selects all of it, which is why
        // nothing below had to change.
        let (complete, sustained) = crate::sustained::analyse_with_cycles(modules);
        let scored_cycle = complete.last().copied().unwrap_or(0);

        for module in modules {
            // A failed or cancelled module contributes nothing. Its metrics are
            // still retained in the bundle as evidence; they just cannot be
            // scored, because a partial workload is not the workload.
            if !matches!(
                module.status,
                ModuleStatus::Completed | ModuleStatus::Degraded
            ) {
                continue;
            }
            if module.cycle != scored_cycle {
                continue;
            }
            let module_id = module.module.id.as_str();
            for metric in &module.metrics {
                let Some(reference) = self.reference.get(module_id, &metric.key) else {
                    unreferenced.push(format!("{module_id}/{}", metric.key));
                    continue;
                };
                if self.includes_stability(reference.category) {
                    if let Some(cv) = metric.summary.cv {
                        cvs.push(cv);
                    }
                }
                // The **anchor's** direction, not the metric's. The bundle is
                // the operator's to write; the reference profile is this
                // scoring model's own, and it is what the server recomputes
                // from. Trusting `metric.direction` meant a bundle could
                // relabel `latency_fsync.mean` as higher-is-better and have a
                // 5 ms fsync normalise to 100x instead of 0.01 - reproduced
                // exactly by the server, because it read the same tampered
                // field, so recomputation agreed and the run validated. It also
                // let a merely *buggy* agent score a mislabelled metric upside
                // down with nothing to catch it.
                let Some(ratio) = normalise(metric.value, reference.value, reference.direction)
                else {
                    unreferenced.push(format!("{module_id}/{}", metric.key));
                    continue;
                };
                by_category
                    .entry(reference.category)
                    .or_default()
                    .push((ratio, reference.weight));
                // Recorded here rather than from the module list, so it names
                // the modules that actually *scored* - one whose every metric
                // went unreferenced contributed nothing and must not appear.
                modules_by_category
                    .entry(reference.category)
                    .or_default()
                    .insert(module_id);
                if let Some(facet) = reference.facet {
                    by_facet
                        .entry(facet)
                        .or_default()
                        .push((ratio, reference.weight));
                }
            }
            instability_flags += module
                .warnings
                .iter()
                .filter(|w| {
                    matches!(
                        w.code,
                        WarningCode::HighVariance
                            | WarningCode::StealTimeObserved
                            | WarningCode::ThermalThrottle
                            | WarningCode::FrequencyDrop
                            // The one signal here that is actually raised at
                            // runtime today. Without it a run contaminated by
                            // a co-resident service throughout would be
                            // rendered as "no instability flags" while every
                            // module it touched was degraded.
                            | WarningCode::ExternalLoad
                    )
                })
                .count();
        }

        // --- categories --------------------------------------------------
        // Emitted in `CategoryKey::ALL` order rather than map order, so the
        // card's category list stays stable regardless of the order metrics
        // happened to arrive in. Recomputation compares it positionally.
        let mut categories: Vec<CategoryOutcome> = Vec::new();
        for key in CategoryKey::ALL {
            let Some(pairs) = by_category.get(&key) else {
                continue;
            };
            if pairs.is_empty() {
                continue;
            }
            if let Some(gm) = weighted_geometric_mean(pairs) {
                let diagnostic = local && key == CategoryKey::Network;
                categories.push(CategoryOutcome {
                    key,
                    label: if diagnostic {
                        "Network (diagnostic)"
                    } else {
                        key.label()
                    }
                    .to_string(),
                    score: gm * REFERENCE_ANCHOR,
                    weight: if diagnostic {
                        0.0
                    } else {
                        key.standard_weight()
                    },
                    metric_count: pairs.len(),
                    modules: modules_by_category
                        .get(&key)
                        .map(|ids| ids.iter().copied().map(str::to_owned).collect())
                        .unwrap_or_default(),
                });
            }
        }

        // --- facets ------------------------------------------------------
        let mut facets: BTreeMap<String, f64> = BTreeMap::new();
        for facet in [Facet::SingleCore, Facet::MultiCore] {
            let Some(pairs) = by_facet.get(&facet) else {
                continue;
            };
            if let Some(gm) = weighted_geometric_mean(pairs) {
                facets.insert(facet.key().to_string(), gm * REFERENCE_ANCHOR);
            }
        }

        // --- stability ---------------------------------------------------
        let median_cv = median(&mut cvs);
        let stability_index = match median_cv {
            Some(cv) => (1.0 - (cv / self.cv_ceiling)).clamp(0.0, 1.0),
            // No variance information at all is not evidence of stability.
            None => 0.5,
        };
        let stability_score = stability_index * REFERENCE_ANCHOR;
        let stability_multiplier =
            (1.0 - self.stability_penalty_span) + self.stability_penalty_span * stability_index;

        // --- total -------------------------------------------------------
        let present: BTreeMap<CategoryKey, f64> =
            categories.iter().map(|c| (c.key, c.score)).collect();
        let missing_required: Vec<CategoryKey> = CategoryKey::required_for_standard_total()
            .into_iter()
            .filter(|k| !present.contains_key(k))
            .collect();

        // The total is computed over the categories that are present. When
        // required categories are missing it is still shown (a partial run is
        // useful) but `total_is_standard` is false and the run must be reported
        // as Partial rather than ranked.
        // A zero-weight category must also stay out of the cap and balance.
        let contributing = categories.iter().filter(|c| c.weight > 0.0);
        let total_pairs: Vec<(f64, f64)> = contributing
            .clone()
            .map(|c| (c.score / REFERENCE_ANCHOR, c.weight))
            .collect();
        let uncapped_total = weighted_geometric_mean(&total_pairs)
            .map(|gm| gm * REFERENCE_ANCHOR * stability_multiplier);
        let category_scores: Vec<f64> = contributing.map(|c| c.score).collect();
        let total = uncapped_total
            .map(|t| apply_weak_link_cap(t, &category_scores, self.weak_link_cap_factor));
        let weak_link_applied = matches!(
            (uncapped_total, total),
            (Some(u), Some(t)) if t < u - 1e-9
        );
        let balance_index = weakest(&category_scores).and_then(|min| {
            geometric_mean(&category_scores).map(|gm| if gm > 0.0 { min / gm } else { 0.0 })
        });

        let (composites, total_is_standard) = if local {
            let complete = complete_modules(modules, scored_cycle, &self.reference);
            let plan = profile.module_ids_v1();
            let standard = matches!(profile, Profile::Standard | Profile::Deep)
                && missing_required.is_empty()
                && modules.len() == plan.len()
                && plan.iter().all(|id| complete.contains_key(id));
            (local_composites(&complete), standard)
        } else {
            (
                historical_composites(&present),
                missing_required.is_empty() && profile.is_standard(),
            )
        };

        // Equal facet weights reproduce Compute for a complete CPU basket.
        // Keep this field for replay, using scaling_efficiency for new runs.
        let efficiency = match (facets.get("multi_core"), facets.get("single_core")) {
            (Some(multi), Some(single)) if !local && *single > 0.0 => {
                Some(geometric_mean(&[*multi, *single]).unwrap_or(*single))
            }
            _ => None,
        };

        ScoreCard {
            scoring_model: self.version.clone(),
            reference_profile: self.reference.name.clone(),
            uncalibrated: !self.reference.calibrated,
            profile,
            total,
            total_is_standard,
            categories,
            facets,
            composites,
            stability_score,
            stability_index,
            stability_multiplier,
            uncapped_total,
            weak_link_applied,
            balance_index,
            efficiency_score: efficiency,
            median_cv,
            instability_flags,
            missing_required_categories: missing_required,
            unreferenced_metrics: unreferenced,
            sustained,
        }
    }
}

/// A partial category can still inform the operator. A named use case
/// requires every anchored key of each named module exactly once. The
/// independent evidence verifier checks units, samples and version contracts.
fn complete_modules<'a>(
    modules: &'a [ModuleResult],
    cycle: u32,
    reference: &ReferenceProfile,
) -> BTreeMap<&'a str, f64> {
    let mut complete = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    for module in modules.iter().filter(|m| m.cycle == cycle) {
        let id = module.module.id.as_str();
        if !seen.insert(id) {
            complete.remove(id);
            continue;
        }
        if module.status != ModuleStatus::Completed || module.error.is_some() {
            continue;
        }
        let prefix = format!("{id}/");
        let pairs: Option<Vec<_>> = reference
            .points
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(key, point)| {
                let name = key.strip_prefix(&prefix)?;
                let mut matching = module.metrics.iter().filter(|m| m.key == name);
                let metric = matching.next()?;
                if matching.next().is_some() || metric.summary.n == 0 {
                    return None;
                }
                Some((
                    normalise(metric.value, point.value, point.direction)?,
                    point.weight,
                ))
            })
            .collect();
        if let Some(ratio) = pairs.and_then(|v| weighted_geometric_mean(&v)) {
            complete.insert(id, ratio);
        }
    }
    complete
}

fn local_composites(complete: &BTreeMap<&str, f64>) -> Vec<CompositeOutcome> {
    CompositeKey::ALL
        .into_iter()
        .filter_map(|key| {
            let pairs: Option<Vec<_>> = key
                .local_weights()
                .iter()
                .map(|(id, weight)| Some((*complete.get(id)?, *weight)))
                .collect();
            let ratio = weighted_geometric_mean(&pairs?)?;
            Some(CompositeOutcome {
                key,
                label: key.label().to_string(),
                score: ratio * REFERENCE_ANCHOR,
                weight_coverage: 1.0,
            })
        })
        .collect()
}

fn historical_composites(present: &BTreeMap<CategoryKey, f64>) -> Vec<CompositeOutcome> {
    CompositeKey::ALL
        .into_iter()
        .filter_map(|composite| {
            let pairs: Vec<(f64, f64)> = composite
                .weights()
                .iter()
                .filter_map(|(cat, w)| present.get(cat).map(|s| (*s / REFERENCE_ANCHOR, *w)))
                .collect();
            let covered: f64 = composite
                .weights()
                .iter()
                .filter(|(cat, _)| present.contains_key(cat))
                .map(|(_, w)| *w)
                .sum();
            // Refuse to publish a workload composite from a fragment of its
            // inputs; below 60% weight coverage the number is noise.
            if covered < 0.60 {
                return None;
            }
            weighted_geometric_mean(&pairs).map(|gm| CompositeOutcome {
                key: composite,
                label: composite.label().to_string(),
                score: gm * REFERENCE_ANCHOR,
                weight_coverage: covered,
            })
        })
        .collect()
}

/// Turns a raw value into a dimensionless ratio against the reference.
///
/// Lower-is-better metrics are inverted exactly once, here. No other code in
/// the crate is allowed to look at [`Direction`], which is what prevents the
/// classic double-inversion bug.
fn normalise(value: f64, reference: f64, direction: Direction) -> Option<f64> {
    if !value.is_finite() || !reference.is_finite() || reference <= 0.0 {
        return None;
    }
    let ratio = match direction {
        Direction::HigherIsBetter => value / reference,
        Direction::LowerIsBetter => {
            if value <= 0.0 {
                // A zero-latency measurement is a broken measurement, not an
                // infinitely fast machine.
                return None;
            }
            reference / value
        }
    };
    (ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

/// Caps the total at `factor` times the weakest measured category.
///
/// # Why a weighted geometric mean is not enough
///
/// A geometric mean penalises imbalance, but only logarithmically. With the
/// local weights, a machine at 5x reference in compute, memory and web
/// but at 0.02x in storage still aggregates above reference. A
/// server whose disk is fifty times slower than a normal one would be reported
/// as *above average*. That is precisely the failure mode the scoring
/// requirements forbid, and it is not a hypothetical: a cloud instance whose
/// burst credits are exhausted, or one on a degraded network-attached volume,
/// looks exactly like this.
///
/// The cap encodes an Amdahl-style observation: real server workloads are
/// pipelines, so a subsystem several times slower than the rest of the machine
/// dominates end-to-end time no matter how fast the other parts are.
///
/// `factor = 4.0` means "the machine as a whole may be claimed to be at most
/// four times as good as its worst measured part". It is high enough never to
/// touch a merely uneven machine (a 2x spread is untouched) and low enough to
/// stop a catastrophic one.
///
/// The cap is *reported*, never hidden: [`ScoreCard::uncapped_total`],
/// [`ScoreCard::weak_link_applied`] and [`ScoreCard::balance_index`] let a
/// reader see exactly what happened and why.
pub fn apply_weak_link_cap(total: f64, category_scores: &[f64], factor: f64) -> f64 {
    match weakest(category_scores) {
        Some(min) if factor > 0.0 => total.min(min * factor),
        _ => total,
    }
}

fn weakest(scores: &[f64]) -> Option<f64> {
    scores
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .fold(None, |acc: Option<f64>, v| {
            Some(match acc {
                Some(cur) => cur.min(v),
                None => v,
            })
        })
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CategoryOutcome {
    pub key: CategoryKey,
    pub label: String,
    pub score: f64,
    pub weight: f64,
    pub metric_count: usize,
    /// Module ids that contributed at least one scored metric here, sorted.
    ///
    /// Without this a category score cannot be compared honestly, because two
    /// runs can compute the same-named category from different workloads. The
    /// Web category is the live example: `php.runtime` roughly doubles the
    /// metric weight in it, and contributes nothing at all on a machine with no
    /// PHP installed. Two `web` runs on identical hardware therefore produce
    /// Web scores built from different baskets, and until now nothing in the
    /// bundle said so - `metric_count` alone cannot distinguish "fewer modules"
    /// from "the same modules measured less".
    ///
    /// A list rather than a hash, because a reader comparing two runs needs to
    /// see *which* workload is missing, not merely that something is.
    #[serde(default)]
    pub modules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompositeOutcome {
    pub key: CompositeKey,
    pub label: String,
    pub score: f64,
    /// Fraction of the composite's declared weight actually backed by data.
    pub weight_coverage: f64,
}

/// The complete, recomputable output of the scoring model for one run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreCard {
    pub scoring_model: String,
    pub reference_profile: String,
    /// True while the reference profile is uncalibrated. Consumers MUST render
    /// this prominently rather than presenting the numbers as final.
    pub uncalibrated: bool,
    pub profile: Profile,
    pub total: Option<f64>,
    /// Historical models check profile and category coverage. The local
    /// model also requires a complete Standard or Deep module plan.
    /// Ranking additionally depends on calibration and independent validation.
    pub total_is_standard: bool,
    pub categories: Vec<CategoryOutcome>,
    /// `single_core` / `multi_core`.
    pub facets: BTreeMap<String, f64>,
    pub composites: Vec<CompositeOutcome>,
    pub stability_score: f64,
    pub stability_index: f64,
    pub stability_multiplier: f64,
    /// The total before the weak-link cap. Published so the cap is auditable.
    pub uncapped_total: Option<f64>,
    /// True when the weak-link cap actually reduced the total.
    pub weak_link_applied: bool,
    /// Weakest contributing category divided by their geometric mean, in
    /// `(0, 1]`. 1.0 is a perfectly balanced machine.
    pub balance_index: Option<f64>,
    /// Present only on historical score cards with two CPU facets.
    pub efficiency_score: Option<f64>,
    pub median_cv: Option<f64>,
    pub instability_flags: usize,
    pub missing_required_categories: Vec<CategoryKey>,
    /// Metrics that had no reference anchor. Surfaced instead of dropped, so a
    /// module that silently stopped contributing is visible.
    pub unreferenced_metrics: Vec<String>,
    /// How much of its opening performance the machine still had at the end.
    ///
    /// `None` unless the run cycled, which today means the `endurance` profile.
    /// Absent rather than 1.0: a run that was never given time to decline has
    /// not demonstrated that it would not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sustained: Option<crate::sustained::SustainedOutcome>,
}

impl ScoreCard {
    /// Exponent of a present category in the weighted geometric mean.
    /// This is a view of the recorded weights before stability and capping.
    /// Facets are outside the category vector and carry no additional weight.
    pub fn mean_weight(&self, key: CategoryKey) -> Option<f64> {
        let weight = self.categories.iter().find(|row| row.key == key)?.weight;
        let sum: f64 = self.categories.iter().map(|row| row.weight).sum();
        if weight > 0.0 && sum.is_finite() && sum >= weight {
            Some(weight / sum)
        } else {
            None
        }
    }

    /// Project a score onto the event wire format. Facets have zero weight
    /// to keep them distinct from the aggregate's category contributions.
    pub fn to_event(&self, provisional: bool) -> ScoreEvent {
        ScoreEvent {
            scoring_model: self.scoring_model.clone(),
            provisional,
            total: self.total,
            categories: self
                .categories
                .iter()
                .map(|c| CategoryScore {
                    key: c.key.key().to_string(),
                    label: c.label.clone(),
                    score: c.score,
                    weight: c.weight,
                })
                .chain(self.facets.iter().map(|(key, score)| CategoryScore {
                    key: key.clone(),
                    label: key.replace('_', " "),
                    score: *score,
                    weight: 0.0,
                }))
                .collect(),
            uncalibrated: self.uncalibrated,
        }
    }
    pub fn category(&self, key: CategoryKey) -> Option<f64> {
        self.categories
            .iter()
            .find(|c| c.key == key)
            .map(|c| c.score)
    }

    /// Sustained Performance Score, when the run measured one.
    pub fn sustained_score(&self) -> Option<f64> {
        self.sustained.as_ref().map(|s| s.score)
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {

    /// A published model must stay recomputable after the model moves on.
    ///
    /// Recomputing the score from the raw metrics is the anti-tamper check, and
    /// it needs the model that produced the score. When `dbs/0.2.0-dev` stopped
    /// anchoring the network latency metrics, every bundle in
    /// `corpus/2026-08/` (signed under `dbs/0.1.0-dev`, and published precisely
    /// so the claims in `docs/FIELD-EVIDENCE.md` could be checked) would have
    /// failed recomputation against the newest model and been reported
    /// `Invalid`.
    ///
    /// So this is not a nicety. Deleting `for_version`'s older arm silently
    /// destroys the evidence the project rests on.
    #[test]
    fn a_superseded_model_is_still_recomputable_and_differs_from_the_current_one() {
        let current = ScoringModel::for_version(SCORING_MODEL_VERSION)
            .expect("the current model must be selectable by its own version");
        assert_eq!(current.version, SCORING_MODEL_VERSION);

        let old = ScoringModel::for_version("dbs/0.1.0-dev")
            .expect("a model this build has published must stay recomputable");
        assert_eq!(old.version, "dbs/0.1.0-dev");

        // The five network latency metrics have anchors only in 0.1.
        for key in [
            "ttfb.mean",
            "tcp_connect.mean",
            "tcp_connect.jitter",
            "tls_handshake.mean",
            "dns_resolve.mean",
        ] {
            assert!(
                old.reference.get("network.transfer", key).is_some(),
                "dbs/0.1.0-dev scored network.transfer/{key} and must still say so"
            );
            assert!(
                current.reference.get("network.transfer", key).is_none(),
                "the current model must not score network.transfer/{key}"
            );
        }

        // Throughput has anchors in all versions. Its contribution to
        // Total changed independently in 0.3.
        for key in ["download.single", "download.multi"] {
            assert!(old.reference.get("network.transfer", key).is_some());
            assert!(current.reference.get("network.transfer", key).is_some());
        }

        // An unknown model stays unrecomputable, which callers treat as fatal.
        // Version selection must not become a way to wave anything through.
        for known in crate::KNOWN_MODELS {
            assert!(ScoringModel::for_version(known).is_some(), "{known}");
        }
        assert!(ScoringModel::for_version("dbs/99.0.0-fictional").is_none());
        assert!(ScoringModel::for_version("").is_none());
    }
    use super::*;
    use darcbench_protocol::metrics::{Metric, MetricSample};
    use darcbench_protocol::stats::summarize;
    use darcbench_protocol::{ModuleId, ModuleRef};

    fn metric(key: &str, value: f64, samples: &[f64]) -> Metric {
        Metric {
            key: key.to_string(),
            label: key.to_string(),
            unit: "u".into(),
            direction: Direction::HigherIsBetter,
            value,
            summary: summarize(samples).expect("summary"),
            samples: samples
                .iter()
                .enumerate()
                .map(|(i, v)| MetricSample {
                    rep: i as u32,
                    value: *v,
                    duration_ms: 100.0,
                    warmup: false,
                })
                .collect(),
            outliers: vec![],
            measures_dispersion: false,
            tail_quantile: false,
        }
    }

    /// Anchors belonging to one module, with the module prefix stripped.
    ///
    /// Fixtures must filter: the reference profile carries anchors for every
    /// implemented module, and a `cpu.mixed` result built from all of them
    /// would carry metric keys no `cpu.mixed` anchor can match, quietly
    /// inflating `unreferenced_metrics`.
    fn anchors_for(module: &str) -> Vec<(String, crate::reference::ReferencePoint)> {
        let prefix = format!("{module}/");
        provisional_reference()
            .points
            .into_iter()
            .filter_map(|(key, point)| {
                key.strip_prefix(&prefix)
                    .map(|stripped| (stripped.to_string(), point))
            })
            .collect()
    }

    /// Builds a `cpu.mixed` result whose every metric is `factor` x reference.
    fn cpu_result_at(factor: f64, cv: f64) -> ModuleResult {
        let now = darcbench_protocol::Timestamp::now();
        let metrics = anchors_for("cpu.mixed")
            .into_iter()
            .map(|(key, p)| {
                let v = p.value * factor;
                // With two nonzero residuals, sample variance is 2d²/5.
                let relative = cv * 2.5_f64.sqrt();
                let samples = [v * (1.0 - relative), v * (1.0 + relative), v, v, v, v];
                metric(&key, v, &samples)
            })
            .collect();
        ModuleResult {
            module: ModuleRef {
                id: ModuleId::new("cpu.mixed").expect("id"),
                version: "1.0.0".into(),
            },
            status: ModuleStatus::Completed,
            cycle: 0,
            started_at: now,
            finished_at: now,
            duration_ms: 1000.0,
            metrics,
            warnings: vec![],
            error: None,
            context: Default::default(),
        }
    }

    /// Builds any registered module's result at `factor` x reference.
    pub(super) fn module_result_at(module: &str, factor: f64) -> ModuleResult {
        let now = darcbench_protocol::Timestamp::now();
        let metrics = anchors_for(module)
            .into_iter()
            .map(|(key, p)| {
                let v = p.value * factor;
                Metric {
                    direction: p.direction,
                    ..metric(&key, v, &[v, v, v, v, v])
                }
            })
            .collect();
        ModuleResult {
            module: ModuleRef {
                id: ModuleId::new(module).expect("id"),
                version: "1.0.0".into(),
            },
            status: ModuleStatus::Completed,
            cycle: 0,
            started_at: now,
            finished_at: now,
            duration_ms: 1000.0,
            metrics,
            warnings: vec![],
            error: None,
            context: Default::default(),
        }
    }

    #[test]
    fn variation_reproduces_all_models_and_keeps_network_policy_versioned() {
        let mut cpu = module_result_at("cpu.mixed", 1.);
        let mut network = module_result_at("network.transfer", 1.);
        for m in &mut network.metrics {
            m.summary.cv = Some(0.50);
        }
        cpu.metrics.truncate(1);
        cpu.metrics[0].summary.cv = Some(0.02);
        cpu.metrics
            .push(metric("unrecognised", 10., &[1., 10., 10.]));
        let modules = [network, cpu];
        for id in crate::KNOWN_MODELS {
            let model = ScoringModel::for_version(id).unwrap();
            let card = model.score_run(Profile::Custom, &modules);
            let breakdown = model.variation(&modules).unwrap();
            assert_eq!(card.median_cv, breakdown.median_cv, "{id}");
            let [cpu, network] = breakdown.categories.as_slice() else {
                panic!()
            };
            assert_eq!(cpu.keys.len(), 1);
            assert_eq!(cpu.median_cv, Some(0.02));
            assert!(cpu.included_in_stability);
            assert_eq!(network.category, CategoryKey::Network);
            assert_eq!(network.median_cv, Some(0.5));
            assert_eq!(network.included_in_stability, *id != "dbs/0.3.0-dev");
            if !network.included_in_stability {
                assert_eq!(breakdown.median_cv, cpu.median_cv);
            }
        }
    }

    #[test]
    fn peak_variation_finds_a_partial_degraded_cycle_outside_the_score() {
        let model = ScoringModel::current();
        let mut cpu = module_result_at("cpu.mixed", 1.);
        let mut ram = module_result_at("memory.bandwidth", 1.);
        cpu.cycle = 1;
        ram.cycle = 1;
        cpu.metrics[0].summary.cv = None;
        let mut noisy = cpu.clone();
        noisy.cycle = 2;
        noisy.status = ModuleStatus::Degraded;
        noisy.metrics[1].summary.cv = Some(0.5);
        noisy.metrics[1].samples.clear();
        noisy.metrics[2].summary.cv = Some(0.5);
        let key = format!("cpu.mixed/{}", noisy.metrics[1].key);
        noisy.metrics.reverse();
        let mut later = noisy.clone();
        later.cycle = 3;
        let mut failed = ram.clone();
        failed.cycle = 2;
        failed.status = ModuleStatus::Failed;
        failed.metrics[0].summary.cv = Some(0.8);
        let modules = [later, cpu, noisy, failed, ram];
        let original = model.score_run(Profile::Custom, &modules);
        let detail = model.variation(&modules).unwrap();
        assert_eq!(detail.scored_cycle, 1);
        assert_eq!(detail.median_cv, original.median_cv);
        let cpu = &detail.categories[0];
        assert_eq!(
            (cpu.present, cpu.with_cv, cpu.median_cv),
            (10, 9, Some(0.0))
        );
        assert_eq!(
            cpu.peak,
            Some(PeakVariation {
                cycle: 2,
                cv: 0.5,
                key,
                degraded: true,
                summary_only: true,
            })
        );
        assert_eq!(detail.categories[1].peak.as_ref().unwrap().cv, 0.0);
        assert_eq!(original, model.score_run(Profile::Custom, &modules));
    }

    #[test]
    fn missing_cvs_are_distinct_from_steady_measurements() {
        let model = ScoringModel::current();
        assert!(model.variation(&[]).is_none());
        let mut cpu = module_result_at("cpu.mixed", 1.);
        for metric in &mut cpu.metrics {
            metric.summary.cv = None;
        }
        let report = model.variation(std::slice::from_ref(&cpu)).unwrap();
        assert_eq!(report.median_cv, None);
        assert_eq!(report.categories[0].with_cv, 0);
        assert_eq!(report.categories[0].peak, None);
        cpu.metrics[0].summary.cv = Some(f64::NAN);
        assert!(model.variation(&[cpu]).is_none());
    }

    /// A category score must say which workloads produced it.
    ///
    /// The case this exists for: `php.runtime` is scored into Web and is only
    /// present on a machine with PHP installed. Two `web` runs on identical
    /// hardware therefore compute the Web category from different baskets, and
    /// a reader comparing them has to be able to see that. `metric_count`
    /// cannot carry it - it cannot distinguish "one fewer module" from "the
    /// same modules, measured fewer times".
    #[test]
    fn a_category_names_the_modules_that_produced_it() {
        let model = ScoringModel::current();

        let with_php = model.score_run(
            Profile::Custom,
            &[
                module_result_at("web.static", 1.0),
                module_result_at("php.runtime", 1.0),
            ],
        );
        let without_php = model.score_run(Profile::Custom, &[module_result_at("web.static", 1.0)]);

        let basket = |card: &ScoreCard| {
            card.categories
                .iter()
                .find(|c| c.key == CategoryKey::Web)
                .map(|c| c.modules.clone())
                .unwrap_or_default()
        };

        assert_eq!(
            basket(&with_php),
            vec!["php.runtime".to_string(), "web.static".to_string()],
            "both workloads scored into Web, sorted and deduplicated"
        );
        assert_eq!(
            basket(&without_php),
            vec!["web.static".to_string()],
            "a host with no PHP produces a Web score from one workload"
        );
        assert_ne!(
            basket(&with_php),
            basket(&without_php),
            "the difference between the two baskets must be visible in the card"
        );
    }

    #[test]
    fn keeping_slow_deployment_ratios_preserves_the_order_of_warm_times() {
        let model = ScoringModel::current();
        let score = |warm: f64, retain_ratio: bool| {
            let mut module = module_result_at("deployment.container", 1.0);
            let cold = module
                .metric("build.uncached")
                .expect("reference time")
                .value;
            module
                .metrics
                .retain(|m| m.key != "cache.speedup" || retain_ratio);
            for m in &mut module.metrics {
                let value = match m.key.as_str() {
                    "build.cached" => warm,
                    "cache.speedup" => cold / warm,
                    _ => continue,
                };
                *m = metric(&m.key, value, &[value]);
            }
            model
                .score_run(Profile::Custom, &[module])
                .category(CategoryKey::Deployment)
                .expect("deployment")
        };
        // Preserve the historic model on incomplete observations. A producer
        // discarding the slower ratio would reward that regression.
        assert!((score(1.51, false) - 630.1194167623485).abs() < 1e-9);
        assert!((score(1.50, true) - 550.478980785497).abs() < 1e-9);
        assert!((score(1.51, true) - 549.5315094114388).abs() < 1e-9);
        let series = [0.15, 1.49, 1.50, 1.51, 3.0].map(|t| score(t, true));
        assert!(series.windows(2).all(|pair| pair[1] < pair[0]));
    }

    #[test]
    fn reference_performance_scores_the_anchor() {
        let model = ScoringModel::current();
        let card = model.score_run(Profile::Quick, &[cpu_result_at(1.0, 0.0)]);
        let compute = card.category(CategoryKey::Compute).expect("compute");
        assert!(
            (compute - REFERENCE_ANCHOR).abs() < 1e-6,
            "a machine matching DARC-REF-1 must score exactly {REFERENCE_ANCHOR}, got {compute}"
        );
        assert_eq!(
            card.facets.get("single_core").map(|v| v.round()),
            Some(1000.0)
        );
        assert_eq!(
            card.facets.get("multi_core").map(|v| v.round()),
            Some(1000.0)
        );
    }

    #[test]
    fn scores_are_monotonic_in_performance() {
        let model = ScoringModel::current();
        let slow = model.score_run(Profile::Quick, &[cpu_result_at(0.5, 0.0)]);
        let base = model.score_run(Profile::Quick, &[cpu_result_at(1.0, 0.0)]);
        let fast = model.score_run(Profile::Quick, &[cpu_result_at(2.0, 0.0)]);
        let c = |s: &ScoreCard| s.category(CategoryKey::Compute).expect("compute");
        assert!(c(&slow) < c(&base) && c(&base) < c(&fast));
        assert!(
            (c(&fast) / c(&base) - 2.0).abs() < 1e-6,
            "doubling perf must double the score"
        );
    }

    #[test]
    fn latency_metrics_are_inverted_exactly_once() {
        // Faster (lower) latency must produce a higher ratio.
        let fast = normalise(5.0, 10.0, Direction::LowerIsBetter).expect("ratio");
        let slow = normalise(20.0, 10.0, Direction::LowerIsBetter).expect("ratio");
        assert!(fast > slow, "lower latency must score higher");
        assert!((fast - 2.0).abs() < 1e-12);
        assert!((slow - 0.5).abs() < 1e-12);
        // A nonsensical zero latency is rejected rather than scored infinite.
        assert!(normalise(0.0, 10.0, Direction::LowerIsBetter).is_none());
    }

    #[test]
    fn instability_reduces_the_total_but_is_bounded() {
        let model = ScoringModel::current();
        let stable = model.score_run(Profile::Quick, &[cpu_result_at(1.0, 0.0)]);
        let jittery = model.score_run(Profile::Quick, &[cpu_result_at(1.0, 0.40)]);
        assert!((jittery.median_cv.unwrap() - 0.40).abs() < 1e-12);
        let (a, b) = (stable.total.expect("t"), jittery.total.expect("t"));
        assert!(
            b < a,
            "an unstable machine must not score the same as a stable one"
        );
        assert!(
            b >= a * (1.0 - model.stability_penalty_span) - 1e-9,
            "the stability penalty must stay bounded at {}",
            model.stability_penalty_span
        );
        assert!(jittery.stability_score < stable.stability_score);
    }

    #[test]
    fn partial_runs_are_not_standard() {
        let model = ScoringModel::current();
        let card = model.score_run(Profile::Standard, &[cpu_result_at(1.0, 0.0)]);
        assert!(
            !card.total_is_standard,
            "a compute-only run is not a standard total"
        );
        assert!(card
            .missing_required_categories
            .contains(&CategoryKey::Storage));
        assert!(card
            .missing_required_categories
            .contains(&CategoryKey::Network));
    }

    #[test]
    fn custom_profile_total_is_never_standard() {
        let model = ScoringModel::current();
        let card = model.score_run(Profile::Custom, &[cpu_result_at(1.0, 0.0)]);
        assert!(!card.total_is_standard);
    }

    #[test]
    fn failed_modules_contribute_nothing() {
        let model = ScoringModel::current();
        let mut failed = cpu_result_at(1.0, 0.0);
        failed.status = ModuleStatus::Failed;
        let card = model.score_run(Profile::Quick, &[failed]);
        assert!(card.category(CategoryKey::Compute).is_none());
        assert!(card.total.is_none());
    }

    #[test]
    fn composites_below_coverage_threshold_are_withheld() {
        let model = ScoringModel::current();
        let card = model.score_run(Profile::Quick, &[cpu_result_at(1.0, 0.0)]);
        // Only Compute exists; Build Server is 45% compute-weighted, which is
        // under the 60% coverage floor, so nothing may be published.
        assert!(
            card.composites.is_empty(),
            "composites must not be published from a single category: {:?}",
            card.composites
        );
    }

    #[test]
    fn score_card_is_deterministic() {
        let model = ScoringModel::current();
        let input = [cpu_result_at(1.37, 0.05)];
        let a = model.score_run(Profile::Quick, &input);
        let b = model.score_run(Profile::Quick, &input);
        assert_eq!(
            a, b,
            "scoring must be a pure function for recomputation to work"
        );
    }

    #[test]
    fn unreferenced_metrics_are_reported_not_swallowed() {
        let model = ScoringModel::current();
        let mut result = cpu_result_at(1.0, 0.0);
        result
            .metrics
            .push(metric("brand_new_workload.single", 5.0, &[5.0, 5.0]));
        let card = model.score_run(Profile::Quick, &[result]);
        assert_eq!(
            card.unreferenced_metrics,
            vec!["cpu.mixed/brand_new_workload.single"]
        );
    }

    #[test]
    fn standard_category_weights_sum_to_one() {
        let sum: f64 = CategoryKey::ALL.iter().map(|c| c.standard_weight()).sum();
        assert!(
            (sum - 1.0).abs() < 1e-9,
            "category weights must sum to 1.0, got {sum}"
        );
    }

    #[test]
    fn every_composite_weight_set_sums_to_one() {
        for composite in CompositeKey::ALL {
            let sum: f64 = composite.weights().iter().map(|(_, w)| *w).sum();
            assert!(
                (sum - 1.0).abs() < 1e-9,
                "{} weights sum to {sum}, expected 1.0",
                composite.key()
            );
        }
    }

    // --- weak-link cap ---------------------------------------------------

    /// A scoring model whose reference profile spreads the ten `cpu.mixed`
    /// metrics across the five required categories, so the full aggregation
    /// path (not just a helper) can be exercised with synthetic per-category
    /// performance before the storage/network/web modules exist.
    fn multi_category_model() -> ScoringModel {
        use crate::reference::ReferencePoint;
        let mut model = ScoringModel::current();
        let cats = [
            CategoryKey::Compute,
            CategoryKey::Memory,
            CategoryKey::Storage,
            CategoryKey::Network,
            CategoryKey::Web,
        ];
        // Only the `cpu.mixed` anchors, re-categorised. Including anchors from
        // other modules would produce metric keys the synthetic result cannot
        // match, so half the fixture would silently go unscored.
        let mut points = BTreeMap::new();
        for (i, (key, p)) in anchors_for("cpu.mixed").into_iter().enumerate() {
            points.insert(
                format!("cpu.mixed/{key}"),
                ReferencePoint {
                    value: p.value,
                    direction: p.direction,
                    weight: 1.0,
                    // Two metrics per category, deterministically assigned.
                    category: cats[i % cats.len()],
                    facet: p.facet,
                },
            );
        }
        model.reference.points = points;
        model
    }

    /// Builds a result where each metric is scaled by its category's factor.
    fn result_with_category_factors(
        model: &ScoringModel,
        factors: &[(CategoryKey, f64)],
    ) -> ModuleResult {
        let now = darcbench_protocol::Timestamp::now();
        let metrics = model
            .reference
            .points
            .iter()
            .map(|(full_key, p)| {
                let key = full_key.trim_start_matches("cpu.mixed/");
                let factor = factors
                    .iter()
                    .find(|(c, _)| *c == p.category)
                    .map(|(_, f)| *f)
                    .unwrap_or(1.0);
                let v = p.value * factor;
                metric(key, v, &[v, v, v, v, v, v])
            })
            .collect();
        ModuleResult {
            module: ModuleRef {
                id: ModuleId::new("cpu.mixed").expect("id"),
                version: "1.0.0".into(),
            },
            status: ModuleStatus::Completed,
            cycle: 0,
            started_at: now,
            finished_at: now,
            duration_ms: 1000.0,
            metrics,
            warnings: vec![],
            error: None,
            context: Default::default(),
        }
    }

    #[test]
    fn one_catastrophic_category_cannot_be_hidden() {
        use CategoryKey as C;
        let model = multi_category_model();

        // Excellent everywhere, catastrophic storage: exactly the shape a
        // credit-exhausted cloud instance or a degraded network volume takes.
        let crippled = model.score_run(
            Profile::Standard,
            &[result_with_category_factors(
                &model,
                &[
                    (C::Compute, 5.0),
                    (C::Memory, 5.0),
                    (C::Storage, 0.02),
                    (C::Network, 5.0),
                    (C::Web, 5.0),
                ],
            )],
        );
        let reference_machine = model.score_run(
            Profile::Standard,
            &[result_with_category_factors(&model, &[])],
        );

        let bad = crippled.total.expect("total");
        let base = reference_machine.total.expect("total");

        // Without the cap, the weighted geometric mean alone would have put
        // this machine *above* reference. That regression must never return.
        assert!(
            crippled.uncapped_total.expect("uncapped") > base,
            "precondition: the geometric mean alone does hide the weakness \
             ({:?} vs {base})",
            crippled.uncapped_total
        );
        assert!(
            crippled.weak_link_applied,
            "the weak-link cap must have engaged"
        );
        assert!(
            bad < base * 0.15,
            "a machine with 50x-slow storage scored {bad}; reference is {base}"
        );
        assert!(crippled.balance_index.expect("balance") < 0.1);
    }

    #[test]
    fn weak_link_cap_leaves_merely_uneven_machines_alone() {
        use CategoryKey as C;
        let model = multi_category_model();
        // A 2x spread between best and worst is normal, not pathological.
        let card = model.score_run(
            Profile::Standard,
            &[result_with_category_factors(
                &model,
                &[
                    (C::Compute, 2.0),
                    (C::Memory, 1.5),
                    (C::Storage, 1.0),
                    (C::Network, 2.0),
                    (C::Web, 1.5),
                ],
            )],
        );
        assert!(
            !card.weak_link_applied,
            "a 2x spread must not trigger the cap"
        );
        assert_eq!(card.total, card.uncapped_total);
    }

    #[test]
    fn weak_link_cap_is_a_pure_min() {
        assert_eq!(apply_weak_link_cap(1000.0, &[500.0, 4000.0], 4.0), 1000.0);
        assert_eq!(apply_weak_link_cap(1000.0, &[100.0, 4000.0], 4.0), 400.0);
        // No categories: nothing to cap against, total passes through.
        assert_eq!(apply_weak_link_cap(1000.0, &[], 4.0), 1000.0);
    }

    #[test]
    fn balanced_machines_keep_a_balance_index_of_one() {
        let model = multi_category_model();
        let card = model.score_run(
            Profile::Standard,
            &[result_with_category_factors(&model, &[])],
        );
        let bi = card.balance_index.expect("balance");
        assert!(
            (bi - 1.0).abs() < 1e-9,
            "balance index should be 1.0, got {bi}"
        );
    }
}
