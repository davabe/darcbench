//! Bundle validation: the rules that decide what a result is allowed to claim.
//!
//! The same ruleset runs in two places, which is the point:
//!
//! * **In the agent**, so an operator sees immediately why their run is only
//!   `Partial` and does not discover it after uploading.
//! * **In the control plane**, where it is authoritative. The server never
//!   trusts the verdict inside an uploaded bundle; it recomputes it.
//!
//! Recomputation is what makes editing a bundle pointless: the scores are a
//! pure function of the raw metrics, so changing a score without changing the
//! metrics is detected, and changing the metrics breaks the signature.

use darcbench_protocol::metrics::{ModuleStatus, Warning, WarningCode};
use darcbench_protocol::{ResultState, RunState, Verdict, VerdictReason};
use darcbench_scoring::{CategoryKey, ScoringModel};

use crate::bundle::Bundle;
use crate::{evidence, EvidenceCounts, InconsistentMetric};

/// Version of this ruleset. Bundles record which validator judged them.
pub const VALIDATOR_VERSION: &str = "dbv/0.4.0";

/// Maximum coefficient of variation tolerated before a module's contribution
/// is considered too noisy for a comparable score.
const MAX_ACCEPTABLE_CV: f64 = 0.25;

#[derive(Clone, Debug, PartialEq)]
pub struct ValidationOutcome {
    pub verdict: Verdict,
    /// Only strict checks verify the signature. Consumers must require
    /// `Some(true)` before accepting signed evidence.
    pub signature_valid: Option<bool>,
    /// Repetitions and summaries checked on both the local and strict paths.
    pub evidence: Result<EvidenceCounts, InconsistentMetric>,
    /// Reproduction from the reported metric values alone. An exact match
    /// can still accompany inconsistent samples or telemetry. The inner
    /// error names the first differing field of the source score card.
    pub score_card: Option<Result<(), &'static str>>,
    /// True when the samples back the recorded summaries and the source
    /// model reproduces the card. `None` for a local check or unknown model.
    pub recomputation_matched: Option<bool>,
    /// Name of the first metric or score field that disagreed, so a
    /// rejection can say *what* did not add up.
    pub mismatch_field: Option<String>,
}

/// Recheck the signature and the original score card without issuing a
/// server verdict. A local caller lacks that authority even after calibration.
pub fn verify_offline(bundle: &Bundle) -> ValidationOutcome {
    offline_verdict(validate_bundle(bundle, true))
}

fn offline_verdict(mut outcome: ValidationOutcome) -> ValidationOutcome {
    if outcome.verdict.state.is_rankable() {
        outcome.verdict.state = ResultState::SelfReported;
    }
    outcome
}

/// A typed bundle with a checked signature. This says nothing about the
/// measurements, their reproducibility or the identity of the signer.
/// For external files, parse with [`Bundle::from_json`] before conversion.
///
/// The value owns the exact verified contents. Borrow it for subsequent
/// checks, or consume it to recover a mutable bundle with no proof attached.
///
/// ```compile_fail
/// fn edit(mut checked: darcbench_report::AuthenticatedBundle) {
///     checked.scores.total = Some(1.0);
/// }
/// ```
pub struct AuthenticatedBundle(Bundle);

impl TryFrom<Bundle> for AuthenticatedBundle {
    type Error = crate::SigningError;

    fn try_from(bundle: Bundle) -> Result<Self, Self::Error> {
        bundle.verify_signature()?;
        Ok(Self(bundle))
    }
}

impl std::ops::Deref for AuthenticatedBundle {
    type Target = Bundle;

    fn deref(&self) -> &Bundle {
        &self.0
    }
}

impl AuthenticatedBundle {
    pub fn into_inner(self) -> Bundle {
        self.0
    }

    /// Recompute the evidence, score and local verdict on this signed input.
    pub fn verify_offline(&self) -> ValidationOutcome {
        offline_verdict(assess(Source::Authenticated(self)))
    }
}

enum Source<'a> {
    Local(&'a Bundle),
    Strict(&'a Bundle),
    Authenticated(&'a AuthenticatedBundle),
}

/// Applies the ruleset to a bundle.
///
/// `server_side` selects the stricter path: it additionally requires a valid
/// signature and score recomputation, and can award states above
/// `SelfReported` only for calibrated standard totals. The agent calls it
/// with `false` during a run and uses [`verify_offline`] to check a file.
pub fn validate_bundle(bundle: &Bundle, server_side: bool) -> ValidationOutcome {
    assess(if server_side {
        Source::Strict(bundle)
    } else {
        Source::Local(bundle)
    })
}

fn assess(source: Source<'_>) -> ValidationOutcome {
    let bundle = match source {
        Source::Local(b) | Source::Strict(b) => b,
        Source::Authenticated(b) => &b.0,
    };
    let mut reasons: Vec<VerdictReason> = Vec::new();
    let mut fatal = false;

    // --- run completion -------------------------------------------------
    match bundle.run.state {
        RunState::Completed => {}
        RunState::Cancelled => {
            reasons.push(VerdictReason::Interrupted);
            fatal = true;
        }
        _ => {
            reasons.push(VerdictReason::Interrupted);
            fatal = true;
        }
    }

    // --- protocol / schema compatibility ---------------------------------
    if bundle.meta.schema != darcbench_protocol::BUNDLE_SCHEMA_VERSION {
        reasons.push(VerdictReason::IncompatibleBenchmarkVersion {
            found: bundle.meta.schema.clone(),
            expected: darcbench_protocol::BUNDLE_SCHEMA_VERSION.to_string(),
        });
        fatal = true;
    }

    if bundle.meta.protocol != darcbench_protocol::PROTOCOL_VERSION {
        reasons.push(VerdictReason::IncompatibleBenchmarkVersion {
            found: bundle.meta.protocol.clone(),
            expected: darcbench_protocol::PROTOCOL_VERSION.to_string(),
        });
        fatal = true;
    }

    // --- build profile ----------------------------------------------------
    // A debug build runs several times slower than a release build. Comparing
    // the two would be meaningless, so a debug bundle is never comparable.
    if bundle.meta.build_profile != "release" {
        reasons.push(VerdictReason::IncompatibleBenchmarkVersion {
            found: format!("build_profile={}", bundle.meta.build_profile),
            expected: "build_profile=release".to_string(),
        });
    }

    // The model that produced the signed card also decides which network
    // latencies were scored. A rescore target must never change this verdict.
    let source_model = ScoringModel::for_version(&bundle.scores.scoring_model);
    let evidence = evidence::check_bundle(bundle, source_model.as_ref());
    if evidence.is_err() {
        reasons.push(VerdictReason::ScoreRecomputationMismatch);
        fatal = true;
    }

    // --- module outcomes --------------------------------------------------
    for module in &bundle.modules {
        if evidence::idle_web_windows(module).next().is_some() {
            reasons.push(VerdictReason::LoadGeneratorSaturated {
                module: module.module.id.clone(),
            });
        }
        if module.status == ModuleStatus::Completed
            && evidence::unresolved_cache_latencies(module)
                .next()
                .is_some()
        {
            reasons.push(VerdictReason::ModuleDegraded {
                module: module.module.id.clone(),
                reason: "A Valkey PING latency was zero at the client timer resolution.".into(),
            });
        }
        if module.status == ModuleStatus::Completed
            && evidence::unresolved_web_latencies(module).next().is_some()
        {
            reasons.push(VerdictReason::ModuleDegraded {
                module: module.module.id.clone(),
                reason: "A measured Web latency was zero despite successful responses.".into(),
            });
        }
        // Earlier storage workloads could publish a zero p99. Retain their
        // original arithmetic while exposing the lost timing information.
        if module.status == ModuleStatus::Completed
            && evidence::unresolved_storage_tails(module).next().is_some()
        {
            reasons.push(VerdictReason::ModuleDegraded {
                module: module.module.id.clone(),
                reason: "A measured QD1 p99 fell below timer resolution.".into(),
            });
        }
        match module.status {
            ModuleStatus::Completed => {}
            ModuleStatus::Degraded => {
                // Report *why* it was degraded. A module can now be degraded by
                // any measurement-invalidating warning, so calling every one of
                // them "excessive variance" would tell a reader to re-run on a
                // quieter machine when the real answer might be that this
                // machine cannot produce a comparable number at all.
                reasons.push(degradation_reason(module));
            }
            ModuleStatus::Failed => {
                reasons.push(VerdictReason::ModuleFailed {
                    module: module.module.id.clone(),
                });
            }
            ModuleStatus::Cancelled => {
                reasons.push(VerdictReason::Interrupted);
                fatal = true;
            }
            ModuleStatus::Skipped => {
                reasons.push(VerdictReason::RequiredModuleMissing {
                    module: module.module.id.clone(),
                });
            }
        }

        for metric in &module.metrics {
            if !cv_is_evidence_of_instability(
                source_model.as_ref(),
                module.module.id.as_str(),
                metric,
            ) {
                continue;
            }
            // `Summary::is_unstable` and not a bare `cv > bound`, so the
            // validator asks the same question the modules ask - and asks it
            // about the value the metric reports, which is the median.
            if metric.summary.is_unstable(MAX_ACCEPTABLE_CV) {
                reasons.push(VerdictReason::ExcessiveVariance {
                    module: module.module.id.clone(),
                });
                break;
            }
        }
    }

    // --- required metadata -------------------------------------------------
    for (field, present) in [
        (
            "environment.cpu.logical_cpus",
            bundle.environment.cpu.logical_cpus > 0,
        ),
        (
            "environment.memory.total_bytes",
            bundle.environment.memory.total_bytes > 0,
        ),
        (
            "run.environment_digest",
            !bundle.run.environment_digest.is_empty(),
        ),
        ("run.events_digest", !bundle.run.events_digest.is_empty()),
    ] {
        if !present {
            reasons.push(VerdictReason::MissingMetadata {
                field: field.to_string(),
            });
        }
    }

    // --- clock sanity ------------------------------------------------------
    if bundle.run.finished_at < bundle.run.started_at {
        reasons.push(VerdictReason::ClockAnomaly);
        fatal = true;
    }

    // --- profile -----------------------------------------------------------
    if !bundle.run.profile.is_standard() {
        reasons.push(VerdictReason::CustomProfile);
    }

    // --- signature and recomputation (server path only) ---------------------
    //
    // This runs *before* the eligibility checks below, because on the server
    // path the recomputed score card - not the one in the bundle - is what
    // those checks must be based on.
    let mut score_card = None;
    let mut mismatch_field = evidence.err().map(|issue| issue.to_string());
    let mut recomputed_scores = None;

    let signature_valid = match source {
        Source::Local(_) => None,
        Source::Strict(b) => Some(b.verify_signature().is_ok()),
        Source::Authenticated(_) => Some(true),
    };
    if let Some(valid) = signature_valid {
        if !valid {
            reasons.push(VerdictReason::SignatureInvalid);
            fatal = true;
        }

        // The model the *bundle* declares, not whichever is newest. A score can
        // only be recomputed by the model that produced it, so verifying
        // against `current()` alone would have made every bundle ever signed
        // unverifiable the first time the model moved.
        if let Some(model) = source_model {
            let recomputed = model.score_run(bundle.run.profile, &bundle.modules);
            score_card = Some(scores_match(&recomputed, &bundle.scores));
            if let Some(Err(field)) = score_card {
                if evidence.is_ok() {
                    reasons.push(VerdictReason::ScoreRecomputationMismatch);
                }
                mismatch_field.get_or_insert_with(|| field.to_string());
                fatal = true;
            }
            recomputed_scores = Some(recomputed);
        } else {
            // A model this server does not implement cannot be recomputed, and
            // a score the server cannot recompute has not been validated by
            // anything. Falling through to `Validated` here would make
            // arbitrary numbers rankable simply by naming an unknown model, so
            // an unrecognised model is fatal rather than merely unchecked.
            //
            // Unchanged by version selection: knowing an older model and
            // declining to check it are different things, and only the second
            // is dangerous. `for_version` returning `None` still means nobody
            // here can say whether these numbers follow from those metrics.
            reasons.push(VerdictReason::IncompatibleBenchmarkVersion {
                found: bundle.scores.scoring_model.clone(),
                expected: ScoringModel::current().version.clone(),
            });
            fatal = true;
        }
    }

    // --- missing required categories ---------------------------------------
    //
    // Derived from the recomputed card when there is one. Trusting the
    // bundle's own `missing_required_categories` would let an uploader clear
    // the list, keep every score identical, re-sign, and dodge the `Partial`
    // downgrade.
    let authoritative_scores = recomputed_scores.as_ref().unwrap_or(&bundle.scores);
    let missing_required = !authoritative_scores.missing_required_categories.is_empty();
    for category in &authoritative_scores.missing_required_categories {
        // Represented as a missing module because that is what a reader needs
        // to act on: the category is empty because nothing filled it.
        if let Ok(id) = darcbench_protocol::ModuleId::new(placeholder_module_for(*category)) {
            reasons.push(VerdictReason::RequiredModuleMissing { module: id });
        }
    }

    // A verdict is a set of distinct facts about why a run is what it is, and a
    // human reads it. The same reason can be reached by two routes - a module
    // degraded by high variance, and a metric of that module also exceeding the
    // validator's own CV ceiling - and listing it twice adds no information.
    // Stable dedup, so the agent and the server produce byte-identical verdicts.
    let mut seen = std::collections::HashSet::new();
    reasons.retain(|reason| seen.insert(reason.clone()));

    let state = if fatal {
        ResultState::Invalid
    } else if !bundle.run.profile.is_standard() {
        ResultState::Custom
    } else if missing_required || reasons.iter().any(is_partial_reason) {
        ResultState::Partial
    } else if signature_valid.is_some() {
        // A matching calculation can still use provisional anchors or a
        // workload version whose complete metric contract is unknown.
        if !authoritative_scores.uncalibrated
            && evidence.is_ok_and(|counts| counts.comparison_facts_checked())
            && bundle.run.comparability_not_recorded.is_empty()
            && authoritative_scores.total_is_standard
            && authoritative_scores.total.is_some()
            && bundle.run.profile == darcbench_protocol::Profile::Standard
        {
            ResultState::Validated
        } else {
            ResultState::SelfReported
        }
    } else {
        bundle.local_result_state()
    };

    ValidationOutcome {
        verdict: Verdict {
            state,
            reasons,
            validator_version: VALIDATOR_VERSION.to_string(),
        },
        signature_valid,
        evidence,
        score_card,
        recomputation_matched: score_card.map(|card| card.is_ok() && evidence.is_ok()),
        mismatch_field,
    }
}

/// Whether this metric's variation between repetitions is evidence that the
/// *machine* was unsteady, which is the only thing [`MAX_ACCEPTABLE_CV`] is
/// entitled to conclude from it.
///
/// True for a central estimator - a median throughput, a mean latency. Those
/// move between repetitions because the machine moved, so a wide spread means
/// the number cannot be compared with another machine's.
///
/// False for two kinds of metric, for two different reasons, and both were
/// found the same way: by a healthy run being downgraded to `Partial`, which
/// is not rankable.
///
/// A metric that *measures* dispersion reports a spread as its value.
/// `network.transfer/tcp_connect.jitter` is that: a jitter figure steady across
/// repetitions would describe a suspiciously quiet network, not a good
/// measurement. Ordinary internet jitter made every host unrankable.
///
/// A tail quantile is an extreme order statistic. `storage.mixed`'s
/// `latency_write_4k.p99` is estimated from the slowest 1% of a finite sample,
/// where a few operations decide the answer; it moves on a machine behaving
/// perfectly. On a 2013 SATA SSD it varied 65% between repetitions while every
/// throughput metric in the same module held within 4.4% - so the run was
/// unrankable on the strength of the one metric whose job is to describe an
/// erratic tail. `docs/FIELD-EVIDENCE.md` records that corpus.
///
/// Since dbs/0.2.0-dev, latency to a third party is diagnostic. Use the
/// source model's anchors to retain the former policy on historical runs.
fn cv_is_evidence_of_instability(
    model: Option<&ScoringModel>,
    module: &str,
    metric: &darcbench_protocol::Metric,
) -> bool {
    let diagnostic_path = module == "network.transfer"
        && matches!(
            metric.key.as_str(),
            "dns_resolve.mean"
                | "tcp_connect.mean"
                | "tcp_connect.jitter"
                | "tls_handshake.mean"
                | "ttfb.mean"
        )
        && model.is_some_and(|model| model.reference.get(module, &metric.key).is_none());
    !metric.measures_dispersion && !metric.tail_quantile && !diagnostic_path
}

/// Reasons that make a run unrankable.
///
/// Written as an exhaustive `match` rather than a `matches!` list, because the
/// list form let two reasons fall through it silently.
/// [`VerdictReason::LoadGeneratorSaturated`] was one of them: `degradation_reason`
/// produces it for a degraded module, and a degraded module is meant to make
/// the run `Partial` - but the reason it produced was not in the list, so a run
/// whose only fault was a saturated injector came out `Validated`. That is
/// precisely the outcome `docs/BENCHMARK-METHODOLOGY.md` forbids when it says
/// `GeneratorSaturated` "invalidates the result", and it would have made
/// Phase 3's exit criterion false while every individual piece looked right.
///
/// "Invalidates" there is the methodology's loose phrasing; §6 of the same
/// document is the precise rule, and it puts a degraded module under `Partial`.
/// The distinction matters: `Invalid` is for a run whose evidence cannot be
/// trusted at all - cancelled, clock-anomalous, badly signed - and a saturated
/// generator produced honest measurements of the wrong thing. They are kept and
/// they are not ranked.
fn is_partial_reason(reason: &VerdictReason) -> bool {
    match reason {
        VerdictReason::RequiredModuleMissing { .. }
        | VerdictReason::ModuleFailed { .. }
        | VerdictReason::ExcessiveVariance { .. }
        | VerdictReason::ModuleDegraded { .. }
        | VerdictReason::LoadGeneratorSaturated { .. }
        | VerdictReason::ErrorRateExceeded
        | VerdictReason::IncompatibleBenchmarkVersion { .. }
        | VerdictReason::MissingMetadata { .. } => true,
        // Fatal on their own path, so they never need to be counted here: by
        // the time one of these is present, `fatal` is already set and the
        // state is `Invalid` regardless of what this function says.
        VerdictReason::Interrupted
        | VerdictReason::ClockAnomaly
        | VerdictReason::SignatureInvalid
        | VerdictReason::ScoreRecomputationMismatch
        | VerdictReason::ReplayDetected
        | VerdictReason::EnvironmentChangedMidRun
        | VerdictReason::InsufficientDiskSpace => false,
        // Not a fault. A custom profile is unrankable for its own reason, which
        // `validate_bundle` applies before this is consulted.
        VerdictReason::CustomProfile => false,
    }
}

/// Why a degraded module was degraded, phrased from its own warnings.
///
/// High variance keeps its dedicated reason because it is the common case and
/// has a clear remedy - run it again on a quieter machine. Anything else is
/// reported with the module's own message, because the module is the only thing
/// that knows what condition it failed.
fn degradation_reason(module: &darcbench_protocol::ModuleResult) -> VerdictReason {
    let id = module.module.id.clone();
    let mut declared: Option<&Warning> = None;
    for warning in &module.warnings {
        match warning.code {
            WarningCode::HighVariance => return VerdictReason::ExcessiveVariance { module: id },
            WarningCode::GeneratorSaturated => {
                return VerdictReason::LoadGeneratorSaturated { module: id }
            }
            code if code.degrades_result() => declared = declared.or(Some(warning)),
            _ => {}
        }
    }
    match declared {
        Some(warning) => VerdictReason::ModuleDegraded {
            module: id,
            reason: warning.message.clone(),
        },
        // Degraded with no degrading warning should be unreachable, but a
        // verdict that says nothing is worse than one that says "unspecified".
        None => VerdictReason::ModuleDegraded {
            module: id,
            reason: "the module reported itself degraded without a reason".to_string(),
        },
    }
}

/// The module expected to fill a category, used to phrase "required module
/// missing" in terms a reader can act on.
fn placeholder_module_for(category: CategoryKey) -> &'static str {
    match category {
        CategoryKey::Compute => "cpu.mixed",
        CategoryKey::Memory => "memory.bandwidth",
        CategoryKey::Storage => "storage.mixed",
        CategoryKey::Network => "network.transfer",
        CategoryKey::Web => "web.static",
        CategoryKey::Database => "database.oltp",
        CategoryKey::Deployment => "deployment.container",
    }
}

/// The same numerical comparison applies to live and final calculations.
pub(crate) fn score_value_matches(x: Option<f64>, y: Option<f64>) -> bool {
    const TOLERANCE: f64 = 1e-6;
    match (x, y) {
        (None, None) => true,
        (Some(x), Some(y)) => (x - y).abs() <= TOLERANCE * x.abs().max(1.0),
        _ => false,
    }
}

/// Compares a recomputed score card against the one in the bundle.
///
/// Returns the name of the first field that disagrees, so a mismatch is
/// actionable rather than an opaque rejection.
///
/// **Every field is compared.** Checking only the headline numbers would leave
/// the rest of the card trusted from the bundle, and several of those fields
/// drive eligibility: clearing `missing_required_categories` while keeping the
/// totals identical would dodge the `Partial` downgrade entirely. If a field
/// exists on `ScoreCard`, it is either compared here or is a copy of an input
/// that is compared elsewhere.
///
/// Numeric fields use a relative tolerance rather than exact equality:
/// recomputation happens on a different machine, and `ln`/`exp` are not
/// required to be bit-identical across libm implementations. Structural fields
/// (booleans, keys, category lists) are compared exactly, because there is no
/// legitimate reason for those to drift.
fn scores_match(
    recomputed: &darcbench_scoring::ScoreCard,
    claimed: &darcbench_scoring::ScoreCard,
) -> Result<(), &'static str> {
    let close = score_value_matches;
    let check = |ok: bool, field: &'static str| if ok { Ok(()) } else { Err(field) };

    // --- identity ------------------------------------------------------
    check(
        recomputed.scoring_model == claimed.scoring_model,
        "scoring_model",
    )?;
    check(
        recomputed.reference_profile == claimed.reference_profile,
        "reference_profile",
    )?;
    check(
        recomputed.uncalibrated == claimed.uncalibrated,
        "uncalibrated",
    )?;
    check(recomputed.profile == claimed.profile, "profile")?;

    // --- headline ------------------------------------------------------
    check(close(recomputed.total, claimed.total), "total")?;
    check(
        recomputed.total_is_standard == claimed.total_is_standard,
        "total_is_standard",
    )?;
    check(
        close(recomputed.uncapped_total, claimed.uncapped_total),
        "uncapped_total",
    )?;
    check(
        recomputed.weak_link_applied == claimed.weak_link_applied,
        "weak_link_applied",
    )?;
    check(
        close(recomputed.balance_index, claimed.balance_index),
        "balance_index",
    )?;

    // --- stability and efficiency ---------------------------------------
    check(
        close(
            Some(recomputed.stability_score),
            Some(claimed.stability_score),
        ),
        "stability_score",
    )?;
    check(
        close(
            Some(recomputed.stability_index),
            Some(claimed.stability_index),
        ),
        "stability_index",
    )?;
    check(
        close(
            Some(recomputed.stability_multiplier),
            Some(claimed.stability_multiplier),
        ),
        "stability_multiplier",
    )?;
    check(
        close(recomputed.efficiency_score, claimed.efficiency_score),
        "efficiency_score",
    )?;
    check(close(recomputed.median_cv, claimed.median_cv), "median_cv")?;
    check(
        recomputed.instability_flags == claimed.instability_flags,
        "instability_flags",
    )?;

    // --- categories ------------------------------------------------------
    check(
        recomputed.categories.len() == claimed.categories.len(),
        "categories.len",
    )?;
    for (a, b) in recomputed.categories.iter().zip(&claimed.categories) {
        check(a.key == b.key, "categories.key")?;
        check(a.label == b.label, "categories.label")?;
        check(close(Some(a.score), Some(b.score)), "categories.score")?;
        check(close(Some(a.weight), Some(b.weight)), "categories.weight")?;
        check(a.metric_count == b.metric_count, "categories.metric_count")?;
        // The basket is part of what a category score means, so a bundle
        // claiming a Web score built from two modules while its metrics back
        // only one must not validate.
        check(a.modules == b.modules, "categories.modules")?;
    }

    // --- facets ------------------------------------------------------------
    check(
        recomputed.facets.len() == claimed.facets.len(),
        "facets.len",
    )?;
    for ((ka, va), (kb, vb)) in recomputed.facets.iter().zip(&claimed.facets) {
        check(ka == kb, "facets.key")?;
        check(close(Some(*va), Some(*vb)), "facets.score")?;
    }

    // --- composites ----------------------------------------------------------
    check(
        recomputed.composites.len() == claimed.composites.len(),
        "composites.len",
    )?;
    for (a, b) in recomputed.composites.iter().zip(&claimed.composites) {
        check(a.key == b.key, "composites.key")?;
        check(a.label == b.label, "composites.label")?;
        check(close(Some(a.score), Some(b.score)), "composites.score")?;
        check(
            close(Some(a.weight_coverage), Some(b.weight_coverage)),
            "composites.coverage",
        )?;
    }

    // --- sustained performance --------------------------------------------------
    //
    // The endurance profile's headline number, and for an endurance run the one
    // most worth faking: it is the whole answer to "does this machine hold up".
    // It went uncompared for a while, which meant an otherwise honest bundle
    // could claim it never declined and be recomputed, matched and marked
    // `Validated` - the exact failure the recomputation exists to prevent.
    match (&recomputed.sustained, &claimed.sustained) {
        (None, None) => {}
        (Some(recomputed), Some(claimed)) => {
            check(
                close(Some(recomputed.retention), Some(claimed.retention)),
                "sustained.retention",
            )?;
            check(
                close(Some(recomputed.score), Some(claimed.score)),
                "sustained.score",
            )?;
            check(recomputed.cycles == claimed.cycles, "sustained.cycles")?;
            check(
                recomputed.scored_cycle == claimed.scored_cycle,
                "sustained.scored_cycle",
            )?;
            // Per-metric retention is compared key by key, not merely by
            // length: it is the evidence a reader uses to see *what* declined,
            // and a bundle that named the wrong subsystem would be as
            // misleading as one that faked the headline.
            check(
                recomputed.by_metric.len() == claimed.by_metric.len(),
                "sustained.by_metric.len",
            )?;
            for ((ka, va), (kb, vb)) in recomputed.by_metric.iter().zip(&claimed.by_metric) {
                check(ka == kb, "sustained.by_metric.key")?;
                check(close(Some(*va), Some(*vb)), "sustained.by_metric.value")?;
            }
        }
        // A run that claims retention the recomputation cannot produce, or that
        // hides one the recomputation does, is not the run it says it is.
        _ => return Err("sustained.presence"),
    }

    // --- eligibility-bearing fields --------------------------------------------
    check(
        recomputed.missing_required_categories == claimed.missing_required_categories,
        "missing_required_categories",
    )?;
    check(
        recomputed.unreferenced_metrics == claimed.unreferenced_metrics,
        "unreferenced_metrics",
    )?;

    Ok(())
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use darcbench_protocol::Profile;

    /// A metric whose variation is not evidence about the machine must not be
    /// judged for varying - for either reason it can have.
    ///
    /// The regression: `network.transfer/tcp_connect.jitter` is a spread, the
    /// module deliberately exempts it from its own stability warning, and the
    /// validator's blanket CV bound knew nothing about that - so a healthy
    /// standard run came back `ExcessiveVariance` on the one metric whose
    /// variance is the measurement. `Partial` is not rankable, so ordinary
    /// internet jitter made a machine unrankable. Observed on a real run before
    /// this was fixed: jitter CV 0.80 against a bound of 0.25.
    #[test]
    fn a_dispersion_metric_is_not_judged_for_varying() {
        use darcbench_protocol::metrics::{Metric, ModuleResult, ModuleStatus};
        use darcbench_protocol::stats::summarize;
        use darcbench_protocol::{Direction, ModuleId, ModuleRef};

        let noisy = |key: &str, measures_dispersion: bool, tail_quantile: bool| {
            // Samples spread far beyond MAX_ACCEPTABLE_CV.
            let samples = [1.0, 9.0, 2.0, 8.0, 3.0];
            Metric {
                key: key.to_string(),
                label: key.to_string(),
                unit: "ms".into(),
                direction: if key.starts_with("download.") {
                    Direction::HigherIsBetter
                } else {
                    Direction::LowerIsBetter
                },
                value: 3.0,
                summary: summarize(&samples).expect("summary"),
                samples: samples
                    .into_iter()
                    .enumerate()
                    .map(|(rep, value)| darcbench_protocol::MetricSample {
                        rep: rep as u32,
                        warmup: false,
                        duration_ms: 100.0,
                        value,
                    })
                    .collect(),
                outliers: vec![],
                measures_dispersion,
                tail_quantile,
            }
        };

        let now = darcbench_protocol::Timestamp::now();
        let module = |metric: Metric| ModuleResult {
            module: ModuleRef {
                id: ModuleId::new("network.transfer").expect("id"),
                version: "1.0.0".into(),
            },
            status: ModuleStatus::Completed,
            cycle: 0,
            started_at: now,
            finished_at: now,
            duration_ms: 1.0,
            metrics: vec![metric],
            warnings: vec![],
            error: None,
            context: Default::default(),
        };

        let mut flagged = bundle_with(RunState::Completed, Profile::Standard);
        flagged.modules = vec![module(noisy("download.single", false, false))];
        flagged.run.modules = vec![flagged.modules[0].module.clone()];
        let reasons = validate_bundle(&flagged, false).verdict.reasons;
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, VerdictReason::ExcessiveVariance { .. })),
            "an ordinary metric this noisy must still be flagged: {reasons:?}"
        );

        let mut exempt = bundle_with(RunState::Completed, Profile::Standard);
        exempt.scores.scoring_model = "dbs/0.1.0-dev".into();
        exempt.modules = vec![module(noisy("tcp_connect.jitter", true, false))];
        exempt.run.modules = vec![exempt.modules[0].module.clone()];
        let reasons = validate_bundle(&exempt, false).verdict.reasons;
        assert!(
            !reasons
                .iter()
                .any(|r| matches!(r, VerdictReason::ExcessiveVariance { .. })),
            "a dispersion metric must not be flagged for dispersing: {reasons:?}"
        );

        // The same bound, the same fix, a different reason - and this half was
        // found in the field rather than reasoned about. `latency_write_4k.p99`
        // varied 65% between repetitions on a 2013 Intel SATA SSD whose
        // throughput metrics held within 4.4%, and that one metric took the
        // whole run to `Partial`. A p99 is estimated from the slowest 1% of a
        // finite sample: a few operations decide it, so it moves on a machine
        // behaving perfectly. The tail is still reported, and `storage.mixed`
        // still remarks on an erratic one - informationally, because a
        // `HighVariance` warning degrades the module and would put the run back
        // in `Partial` through the other door.
        let mut tail = bundle_with(RunState::Completed, Profile::Standard);
        tail.modules = vec![module(noisy("latency_write_4k.p99", false, true))];
        tail.run.modules = vec![tail.modules[0].module.clone()];
        let reasons = validate_bundle(&tail, false).verdict.reasons;
        assert!(
            !reasons
                .iter()
                .any(|r| matches!(r, VerdictReason::ExcessiveVariance { .. })),
            "a tail quantile must not be flagged for having a moving tail: {reasons:?}"
        );

        // Both exemptions are properties the module declares. A metric that
        // claims neither is judged, whatever its key looks like: the validator
        // must not grow a list of names it treats specially, because that list
        // is a second thing to keep in step with the modules.
        let mut lookalike = bundle_with(RunState::Completed, Profile::Standard);
        lookalike.modules = vec![module(noisy("latency_write_4k.p99", false, false))];
        lookalike.run.modules = vec![lookalike.modules[0].module.clone()];
        let reasons = validate_bundle(&lookalike, false).verdict.reasons;
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, VerdictReason::ExcessiveVariance { .. })),
            "exemption comes from the declared property, not from the key: {reasons:?}"
        );
    }

    #[test]
    fn noisy_path_latency_only_counts_under_the_model_that_scored_it() {
        let mut bundle = field_bundle();
        let key = crate::AgentKey::generate().expect("key");
        let network = &mut bundle.modules[3];
        network.status = ModuleStatus::Completed;
        network.warnings.clear();
        network.metrics.retain(|metric| metric.key == "ttfb.mean");
        let latency = &mut network.metrics[0];
        latency.summary = darcbench_protocol::stats::summarize(&[1.0, 9.0, 2.0, 8.0, 3.0]).unwrap();
        latency.value = latency.summary.median;
        let reason = VerdictReason::ExcessiveVariance {
            module: network.module.id.clone(),
        };
        for (version, expected) in [("dbs/0.1.0-dev", true), ("dbs/0.2.0-dev", false)] {
            let model = ScoringModel::for_version(version).unwrap();
            bundle.scores = model.score_run(bundle.run.profile, &bundle.modules);
            bundle.sign(&key).expect("sign");
            let strict = verify_offline(&bundle);
            assert_eq!(strict.recomputation_matched, Some(true));
            assert_eq!(strict.verdict.reasons.contains(&reason), expected);
            assert_eq!(
                validate_bundle(&bundle, false)
                    .verdict
                    .reasons
                    .contains(&reason),
                expected
            );
        }
    }

    fn bundle_with(state: RunState, profile: Profile) -> Bundle {
        // A compute-only run with a real plan, independent of the test host.
        let mut bundle = field_bundle();
        bundle.signature = None;
        bundle.run.state = state;
        bundle.run.profile = profile;
        bundle.run.modules.truncate(1);
        bundle.modules.truncate(1);
        bundle.scores = ScoringModel::current().score_run(profile, &bundle.modules);
        bundle
    }

    /// The same fact must appear once, however many checks reached it.
    ///
    /// A module degraded by high variance and a metric of that same module
    /// exceeding the validator's CV ceiling are two routes to one conclusion.
    /// Reporting it twice tells a reader nothing and looks like two problems.
    #[test]
    fn verdict_reasons_are_deduplicated() {
        use darcbench_protocol::metrics::{Metric, ModuleResult, Warning, WarningCode};
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        let values = [1.0, 9.0, 2.0, 8.0, 3.0];
        let noisy = Metric {
            key: "demo.metric".into(),
            label: "Demo".into(),
            unit: "IOPS".into(),
            direction: darcbench_protocol::Direction::HigherIsBetter,
            value: 3.0,
            // Well above MAX_ACCEPTABLE_CV, so the per-metric check also fires.
            summary: darcbench_protocol::stats::summarize(&values).unwrap(),
            samples: values
                .into_iter()
                .enumerate()
                .map(|(rep, value)| darcbench_protocol::MetricSample {
                    rep: rep as u32,
                    warmup: false,
                    duration_ms: 100.0,
                    value,
                })
                .collect(),
            outliers: vec![],
            measures_dispersion: false,
            tail_quantile: false,
        };
        let module_ref = darcbench_protocol::ModuleRef {
            id: darcbench_protocol::ModuleId::new("cpu.mixed").expect("id"),
            version: "1.0.0".into(),
        };
        bundle.run.modules[0] = module_ref.clone();
        bundle.modules[0] = ModuleResult {
            module: module_ref.clone(),
            status: darcbench_protocol::metrics::ModuleStatus::Degraded,
            cycle: 0,
            started_at: bundle.run.started_at,
            finished_at: bundle.run.finished_at,
            duration_ms: 1.0,
            metrics: vec![noisy],
            warnings: vec![Warning {
                code: WarningCode::HighVariance,
                message: "noisy".into(),
                metric_key: None,
            }],
            error: None,
            context: Default::default(),
        };

        let reasons = validate_bundle(&bundle, false).verdict.reasons;
        let variance = reasons
            .iter()
            .filter(|r| matches!(r, VerdictReason::ExcessiveVariance { module } if *module == module_ref.id))
            .count();
        assert_eq!(
            variance, 1,
            "both routes reached the same conclusion; it belongs in the verdict once: {reasons:?}"
        );
    }

    #[test]
    fn a_cancelled_run_is_invalid() {
        let outcome = validate_bundle(&bundle_with(RunState::Cancelled, Profile::Standard), false);
        assert_eq!(outcome.verdict.state, ResultState::Invalid);
        assert!(outcome
            .verdict
            .reasons
            .contains(&VerdictReason::Interrupted));
    }

    #[test]
    fn a_custom_profile_is_always_custom_never_ranked() {
        let outcome = validate_bundle(&bundle_with(RunState::Completed, Profile::Custom), false);
        assert_eq!(outcome.verdict.state, ResultState::Custom);
        assert!(!outcome.verdict.state.is_rankable());
        assert!(outcome
            .verdict
            .reasons
            .contains(&VerdictReason::CustomProfile));
    }

    #[test]
    fn a_run_missing_required_categories_is_partial() {
        let outcome = validate_bundle(&bundle_with(RunState::Completed, Profile::Standard), false);
        assert_eq!(outcome.verdict.state, ResultState::Partial);
        assert!(!outcome.verdict.state.is_rankable());
    }

    /// Phase 3's exit criterion, as a test: a saturated generator provably
    /// makes a result unrankable.
    ///
    /// Every piece of this existed separately and the whole did not work.
    /// `GeneratorSaturated` was in `degrades_result`, `degradation_reason`
    /// translated it to `LoadGeneratorSaturated`, and `is_partial_reason` did
    /// not list it - so a run whose only fault was an injector that could not
    /// keep up came out `Validated`. The gap was invisible from any one of the
    /// three files.
    #[test]
    fn a_saturated_load_generator_makes_the_run_unrankable() {
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        bundle.modules[0] = degraded_module(WarningCode::GeneratorSaturated);
        bundle.run.modules[0] = bundle.modules[0].module.clone();
        // Everything a rankable run needs, so the verdict below can only come
        // from the saturation itself.
        bundle.scores.missing_required_categories.clear();

        let outcome = validate_bundle(&bundle, false);
        assert!(
            outcome
                .verdict
                .reasons
                .iter()
                .any(|reason| matches!(reason, VerdictReason::LoadGeneratorSaturated { .. })),
            "the verdict must name the saturation: {:?}",
            outcome.verdict.reasons
        );
        assert_eq!(outcome.verdict.state, ResultState::Partial);
        assert!(
            !outcome.verdict.state.is_rankable(),
            "a latency distribution recorded while the injector could not keep up describes the \
             injector, and must never be ranked"
        );
    }

    /// The companion hole, closed at the same time and for the same reason.
    #[test]
    fn an_excessive_error_rate_is_also_unrankable() {
        assert!(is_partial_reason(&VerdictReason::ErrorRateExceeded));
    }

    fn degraded_module(code: WarningCode) -> darcbench_protocol::ModuleResult {
        let now = darcbench_protocol::Timestamp::now();
        darcbench_protocol::ModuleResult {
            module: darcbench_protocol::ModuleRef {
                id: darcbench_protocol::ModuleId::new("web.static").unwrap(),
                version: "1.0.0".into(),
            },
            status: ModuleStatus::Degraded,
            cycle: 0,
            started_at: now,
            finished_at: now,
            duration_ms: 1.0,
            metrics: vec![],
            warnings: vec![Warning {
                code,
                message: "the load generator, not the system under test, was the bottleneck".into(),
                metric_key: None,
            }],
            error: None,
            context: Default::default(),
        }
    }

    #[test]
    fn a_backwards_clock_invalidates_the_run() {
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        bundle.run.finished_at = bundle
            .run
            .started_at
            .checked_sub(std::time::Duration::from_secs(60))
            .unwrap();
        let outcome = validate_bundle(&bundle, false);
        assert_eq!(outcome.verdict.state, ResultState::Invalid);
        assert!(outcome
            .verdict
            .reasons
            .contains(&VerdictReason::ClockAnomaly));
    }

    #[test]
    fn a_debug_build_is_never_comparable() {
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        bundle.meta.build_profile = "debug".into();
        let outcome = validate_bundle(&bundle, false);
        assert!(outcome.verdict.reasons.iter().any(|r| matches!(
            r,
            VerdictReason::IncompatibleBenchmarkVersion { found, .. } if found.contains("debug")
        )));
        assert!(!outcome.verdict.state.is_rankable());
    }

    #[test]
    fn an_incompatible_schema_is_invalid() {
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        bundle.meta.schema = "darcbench.bundle/99".into();
        assert_eq!(
            validate_bundle(&bundle, false).verdict.state,
            ResultState::Invalid
        );
    }

    #[test]
    fn server_side_validation_rejects_a_missing_signature() {
        let bundle = bundle_with(RunState::Completed, Profile::Standard);
        let outcome = validate_bundle(&bundle, true);
        assert_eq!(outcome.verdict.state, ResultState::Invalid);
        assert!(outcome
            .verdict
            .reasons
            .contains(&VerdictReason::SignatureInvalid));
    }

    #[test]
    fn server_side_validation_recomputes_scores_and_detects_edits() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        // Edit the score, then sign - the signature is valid, but the score no
        // longer follows from the raw metrics.
        bundle.scores.total = Some(999_999.0);
        bundle.sign(&key).expect("sign");
        bundle.verify_signature().expect("signature itself is fine");

        let outcome = validate_bundle(&bundle, true);
        assert_eq!(outcome.recomputation_matched, Some(false));
        assert!(outcome
            .verdict
            .reasons
            .contains(&VerdictReason::ScoreRecomputationMismatch));
        assert_eq!(outcome.verdict.state, ResultState::Invalid);
    }

    #[test]
    fn every_historical_corpus_bundle_keeps_its_signature_and_score() {
        let corpus = [
            include_str!("../../../corpus/2026-08/run_091150b5bd82f17a78f8b500771d65c8.json"),
            include_str!("../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json"),
            include_str!("../../../corpus/2026-08/run_74bbe75ac71300e484bfb5516d334761.json"),
            include_str!("../../../corpus/2026-08/run_80a1e5d06694a48bf4f64fa406993fd6.json"),
            include_str!("../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"),
            include_str!("../../../corpus/2026-08/run_f63fb2c08a39402f8b0cafd8c24491b9.json"),
        ];

        for json in corpus {
            let bundle: Bundle = serde_json::from_str(json).expect("historical bundle");
            bundle
                .verify_signature()
                .expect("historical signature must remain valid");
            let outcome = validate_bundle(&bundle, true);
            let authenticated = AuthenticatedBundle::try_from(bundle.clone()).expect("signature");
            assert_eq!(authenticated.verify_offline(), verify_offline(&bundle));
            assert_eq!(
                crate::html::render_authenticated(&authenticated),
                crate::html::render(&bundle)
            );
            let mut changed = authenticated.into_inner();
            changed.run.duration_ms += 1;
            assert!(AuthenticatedBundle::try_from(changed).is_err());
            assert_eq!(outcome.signature_valid, Some(true));
            assert_eq!(outcome.recomputation_matched, Some(true));
            assert_eq!(outcome.verdict.state, bundle.verdict.state);
            assert_eq!(outcome.verdict.reasons, bundle.verdict.reasons);
            let counts = outcome.evidence.unwrap();
            assert!(!counts.all_contracts_checked());
            assert_eq!(counts.contract_checked_modules, 0);
            assert_eq!(counts.unattempted_modules, 0);
            let expected = if bundle.run.profile == Profile::Quick {
                assert_eq!(counts.unknown_contract_modules, 3);
                assert_eq!(counts.incomplete_modules, 0);
                (31, 2)
            } else {
                assert_eq!(counts.unknown_contract_modules, 5);
                assert_eq!(counts.incomplete_modules, 6);
                (40, 7)
            };
            assert_eq!(
                (counts.sampled_metrics, counts.summary_only_metrics),
                expected
            );
        }
    }

    fn field_bundle() -> Bundle {
        serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .expect("field bundle")
    }

    #[test]
    fn omitted_duplicate_or_unplanned_modules_fail_even_after_rescoring_and_signing() {
        let key = crate::AgentKey::generate().unwrap();
        for (change, mismatch) in [
            ("absent", "run.modules"),
            ("no_plan", "run.modules"),
            ("repeated_plan", "run.modules"),
            ("duplicate", "modules[1].module.id"),
            ("undeclared", "modules[0].module.id"),
            ("version", "modules[0].module.version"),
            ("cycle", "modules[0].cycle"),
            ("telemetry", "telemetry"),
        ] {
            let mut b = field_bundle();
            match change {
                "absent" => {
                    b.modules.pop();
                }
                "no_plan" => b.run.modules.clear(),
                "repeated_plan" => b.run.modules.push(b.run.modules[0].clone()),
                "duplicate" => b.modules[1] = b.modules[0].clone(),
                "undeclared" => {
                    b.run.modules.remove(0);
                }
                "version" => b.run.modules[0].version = "99.0.0".into(),
                "cycle" => b.modules[0].cycle = u32::MAX,
                _ => b.telemetry.cpu_samples = Some(b.telemetry.samples + 1),
            }
            b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
            b.sign(&key).unwrap();
            let verified = verify_offline(&b);
            assert_eq!(verified.signature_valid, Some(true));
            assert_eq!(verified.verdict.state, ResultState::Invalid, "{change}");
            assert_eq!(verified.score_card, Some(Ok(())), "{change}");
            assert_eq!(validate_bundle(&b, false).score_card, None);
            assert_eq!(verified.recomputation_matched, Some(false));
            assert_eq!(
                verified.mismatch_field.as_deref(),
                Some(mismatch),
                "{change}"
            );
            assert_eq!(validate_bundle(&b, false).evidence, verified.evidence);
        }
    }

    #[test]
    fn inconsistent_telemetry_and_card_keep_both_findings() {
        let key = crate::signing::AgentKey::generate().unwrap();
        let mut b = field_bundle();
        b.telemetry.cpu_samples = Some(b.telemetry.samples + 1);
        b.scores.total = Some(123_456.0);
        b.sign(&key).unwrap();
        let checked = verify_offline(&b);
        assert_eq!(checked.mismatch_field.as_deref(), Some("telemetry"));
        assert_eq!(checked.score_card, Some(Err("total")));
        assert_eq!(checked.recomputation_matched, Some(false));
        assert_eq!(
            checked
                .verdict
                .reasons
                .iter()
                .filter(|r| **r == VerdictReason::ScoreRecomputationMismatch)
                .count(),
            1
        );
    }

    #[test]
    fn only_an_interrupted_run_can_leave_the_last_cycle_incomplete() {
        use crate::bundle::CycleWindow;
        let mut b = crate::evidence::io_tests::endurance_bundle(1);
        b.run.modules.truncate(2);
        b.modules.truncate(2);
        b.telemetry.cycle_windows = vec![CycleWindow {
            cycle: 0,
            start: 0,
            end: 0,
        }];
        let evidence = |b: &Bundle| validate_bundle(b, false).evidence;
        assert_eq!(evidence(&b).unwrap_err().field, "run.modules");
        b.telemetry.cycle_windows.push(CycleWindow {
            cycle: 1,
            start: 0,
            end: b.telemetry.samples,
        });
        let mut second = b.modules.clone();
        for m in &mut second {
            m.cycle = 1;
        }
        b.modules.extend(second);
        b.run.duration_ms *= 2;
        evidence(&b).unwrap();
        b.modules[3] = b.modules[2].clone();
        assert_eq!(evidence(&b).unwrap_err().field, "module.id");
        b.modules.pop();
        assert_eq!(evidence(&b).unwrap_err().field, "run.modules");
        b.run.state = RunState::Cancelled;
        assert_eq!(evidence(&b).unwrap().unattempted_modules, 1);
        assert_eq!(
            validate_bundle(&b, false).verdict.state,
            ResultState::Invalid
        );
    }

    #[test]
    fn general_checks_of_a_future_module_are_distinct_from_missing_attempts() {
        let mut b = field_bundle();
        b.run.modules.truncate(3);
        b.modules.truncate(3);
        b.modules[0].module.version = "99.0.0".into();
        // The fabricated future producer does not qualify for the signed
        // historical corpus's pre-MAD summary representation.
        for metric in &mut b.modules[0].metrics {
            let values: Vec<_> = metric
                .samples
                .iter()
                .filter(|s| !s.warmup)
                .map(|s| s.value)
                .collect();
            metric.summary = darcbench_protocol::stats::summarize(&values).unwrap();
        }
        b.run.modules[0] = b.modules[0].module.clone();
        b.modules[1].status = ModuleStatus::Skipped;
        b.modules[1].metrics.clear();
        b.modules[2].status = ModuleStatus::Failed;
        b.modules[2].metrics.clear();
        b.scores = ScoringModel::current().score_run(b.run.profile, &b.modules);
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let checked = validate_bundle(&b, true);
        let counts = checked.evidence.unwrap();
        assert_eq!(counts.unknown_contract_modules, 1);
        assert_eq!(counts.unattempted_modules, 1);
        assert_eq!(counts.incomplete_modules, 1);
        assert!(!counts.all_contracts_checked());
        assert_eq!(checked.signature_valid, Some(true));
        assert_eq!(checked.recomputation_matched, Some(true));
        assert!(!checked.verdict.state.is_rankable());
    }

    #[test]
    fn an_incompatible_event_protocol_is_invalid_despite_a_valid_schema_and_signature() {
        let mut b = field_bundle();
        b.meta.protocol = "darcbench.events/99".into();
        b.sign(&crate::AgentKey::generate().unwrap()).unwrap();
        let verified = verify_offline(&b);
        assert_eq!(verified.signature_valid, Some(true));
        assert_eq!(verified.verdict.state, ResultState::Invalid);
        assert!(verified
            .verdict
            .reasons
            .contains(&VerdictReason::IncompatibleBenchmarkVersion {
                found: b.meta.protocol.clone(),
                expected: darcbench_protocol::PROTOCOL_VERSION.to_owned(),
            }));
    }

    #[test]
    fn a_valid_signature_does_not_make_inconsistent_repetitions_acceptable() {
        let key = crate::AgentKey::generate().expect("key");
        for field in ["summary", "samples", "direction"] {
            let mut bundle = field_bundle();
            let metric = &mut bundle.modules[0].metrics[0];
            match field {
                "summary" => metric.samples.last_mut().unwrap().value *= 2.0,
                "samples" => metric.samples.clear(),
                _ => metric.direction = darcbench_protocol::Direction::LowerIsBetter,
            }
            bundle.sign(&key).expect("sign");
            let strict = verify_offline(&bundle);
            assert_eq!(strict.signature_valid, Some(true));
            assert_eq!(strict.recomputation_matched, Some(false));
            assert_eq!(strict.verdict.state, ResultState::Invalid);
            assert_eq!(
                strict.mismatch_field,
                Some(format!("modules[0].metrics[0].{field}"))
            );
            let local = validate_bundle(&bundle, false);
            assert_eq!(local.evidence, strict.evidence);
            assert_eq!(local.verdict.state, ResultState::Invalid);
        }
    }

    /// Isolate the calibration gate. Use the five real module shapes, but
    /// simulate a quiet standard run so no other rule can downgrade it.
    #[test]
    fn a_clean_signed_dev_run_is_not_rankable() {
        let mut bundle = field_bundle();
        bundle.run.profile = Profile::Standard;
        bundle.run.modules.truncate(5);
        bundle.modules.truncate(5);
        for module in &mut bundle.modules {
            module.status = ModuleStatus::Completed;
            module.warnings.clear();
            for metric in &mut module.metrics {
                for sample in &mut metric.samples {
                    sample.value = metric.value;
                }
                metric.summary =
                    darcbench_protocol::stats::summarize(&vec![metric.value; metric.summary.n])
                        .expect("nonempty");
                metric.outliers.clear();
            }
        }
        let model = ScoringModel::for_version("dbs/0.2.0-dev").expect("supported model");
        bundle.scores = model.score_run(bundle.run.profile, &bundle.modules);
        assert!(bundle.scores.total_is_standard && bundle.scores.uncalibrated);
        bundle.verdict.state = ResultState::Official;
        bundle
            .sign(&crate::AgentKey::generate().expect("key"))
            .expect("sign");
        let strict = validate_bundle(&bundle, true);
        assert_eq!(validate_bundle(&bundle, false).signature_valid, None);
        assert_eq!(strict.signature_valid, Some(true));
        assert_eq!(strict.recomputation_matched, Some(true));
        assert!(strict.verdict.reasons.is_empty());
        assert_eq!(strict.verdict.state, ResultState::SelfReported);
        assert!(!strict.verdict.state.is_rankable());
        assert_eq!(verify_offline(&bundle), strict);
    }

    #[test]
    fn an_honest_signed_bundle_passes_recomputation() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        bundle.sign(&key).expect("sign");
        let outcome = validate_bundle(&bundle, true);
        assert_eq!(outcome.recomputation_matched, Some(true));
        assert!(!outcome
            .verdict
            .reasons
            .contains(&VerdictReason::ScoreRecomputationMismatch));
        // Still Partial, because a compute-only run is not a standard total.
        assert_eq!(outcome.verdict.state, ResultState::Partial);
    }

    /// An unknown scoring model must not fall through to `Validated`.
    ///
    /// Regression: recomputation used to be skipped for an unrecognised model,
    /// leaving no downgrade, so a signed bundle carrying arbitrary scores under
    /// a made-up model version became rankable.
    #[test]
    fn an_unknown_scoring_model_is_rejected_not_waved_through() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        bundle.scores.scoring_model = "dbs/99.0.0-fictional".into();
        bundle.scores.total = Some(999_999.0);
        bundle.scores.missing_required_categories.clear();
        bundle.sign(&key).expect("sign");
        bundle
            .verify_signature()
            .expect("the signature itself is valid");

        let outcome = validate_bundle(&bundle, true);
        assert_eq!(
            outcome.verdict.state,
            ResultState::Invalid,
            "a score the server cannot recompute must never be Validated"
        );
        assert!(!outcome.verdict.state.is_rankable());
        assert!(outcome.verdict.reasons.iter().any(|r| matches!(
            r,
            VerdictReason::IncompatibleBenchmarkVersion { found, .. }
                if found == "dbs/99.0.0-fictional"
        )));
        assert_eq!(outcome.recomputation_matched, None);
        assert_eq!(outcome.score_card, None);
    }

    /// Clearing `missing_required_categories` must not dodge the downgrade.
    ///
    /// Regression: recomputation only compared total, category scores and
    /// stability, so an uploader could empty the missing-categories list, keep
    /// every number identical, re-sign, and turn a `Partial` run into
    /// `Validated`.
    #[test]
    fn clearing_missing_categories_is_detected() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        assert!(
            !bundle.scores.missing_required_categories.is_empty(),
            "precondition: this fixture is genuinely missing categories"
        );
        bundle.scores.missing_required_categories.clear();
        bundle.sign(&key).expect("sign");

        let outcome = validate_bundle(&bundle, true);
        assert_eq!(outcome.score_card, Some(Err("missing_required_categories")));
        assert_eq!(outcome.recomputation_matched, Some(false));
        assert_eq!(
            outcome.mismatch_field.as_deref(),
            Some("missing_required_categories")
        );
        assert_eq!(outcome.verdict.state, ResultState::Invalid);
    }

    /// Even if recomputation somehow agreed, eligibility is decided from the
    /// recomputed card rather than the bundle's own claim.
    #[test]
    fn eligibility_uses_the_recomputed_card() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let mut bundle = bundle_with(RunState::Completed, Profile::Standard);
        bundle.sign(&key).expect("sign");

        let outcome = validate_bundle(&bundle, true);
        assert_eq!(outcome.recomputation_matched, Some(true));
        // The recomputed card knows four categories are missing, so the run is
        // Partial even though nothing was tampered with.
        assert_eq!(outcome.verdict.state, ResultState::Partial);
        assert!(outcome
            .verdict
            .reasons
            .iter()
            .any(|r| matches!(r, VerdictReason::RequiredModuleMissing { .. })));
    }

    #[test]
    fn a_new_signature_cannot_relabel_a_checked_category_or_composite() {
        let key = crate::AgentKey::generate().unwrap();
        for field in ["categories.label", "composites.label"] {
            let mut b = field_bundle();
            if field == "categories.label" {
                b.scores.categories[0].label = "Different category".into();
            } else {
                b.scores.composites[0].label = "Different use case".into();
            }
            b.sign(&key).unwrap();
            let checked = verify_offline(&b);
            assert_eq!(checked.signature_valid, Some(true));
            assert_eq!(checked.recomputation_matched, Some(false));
            assert_eq!(checked.mismatch_field.as_deref(), Some(field));
        }
    }

    #[test]
    fn every_tampered_score_field_is_caught_and_named() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let base = || {
            let mut b = bundle_with(RunState::Completed, Profile::Standard);
            b.sign(&key).expect("sign");
            b
        };

        let mut total = base();
        total.scores.total = Some(4242.0);
        assert_eq!(
            validate_bundle(&total, true).mismatch_field.as_deref(),
            Some("total")
        );

        let mut standard = base();
        standard.scores.total_is_standard = true;
        assert_eq!(
            validate_bundle(&standard, true).mismatch_field.as_deref(),
            Some("total_is_standard")
        );

        let mut stability = base();
        stability.scores.stability_score = 1000.0;
        assert_eq!(
            validate_bundle(&stability, true).mismatch_field.as_deref(),
            Some("stability_score")
        );

        let mut capped = base();
        capped.scores.weak_link_applied = !capped.scores.weak_link_applied;
        assert_eq!(
            validate_bundle(&capped, true).mismatch_field.as_deref(),
            Some("weak_link_applied")
        );

        let mut uncal = base();
        uncal.scores.uncalibrated = false;
        assert_eq!(
            validate_bundle(&uncal, true).mismatch_field.as_deref(),
            Some("uncalibrated")
        );

        let mut facets = base();
        facets.scores.facets.insert("single_core".into(), 9999.0);
        let outcome = validate_bundle(&facets, true);
        assert!(outcome
            .mismatch_field
            .as_deref()
            .is_some_and(|f| f.starts_with("facets")));

        // The endurance profile's headline. A run that never cycled cannot have
        // retained anything, so claiming it is the simplest possible forgery -
        // and it went undetected until this case existed.
        let mut sustained = base();
        sustained.scores.sustained = Some(darcbench_scoring::sustained::SustainedOutcome {
            retention: 1.0,
            score: 1000.0,
            cycles: 12,
            scored_cycle: 11,
            by_metric: Default::default(),
        });
        assert_eq!(
            validate_bundle(&sustained, true).mismatch_field.as_deref(),
            Some("sustained.presence"),
            "a fabricated Sustained Performance Score must not be recomputed as honest"
        );
    }

    /// A guard against the next field going uncompared.
    ///
    /// `scores_match` promises that every field on `ScoreCard` is checked, and
    /// that promise decayed silently once already: `sustained` was added to the
    /// card and not to the comparison, so an endurance run's headline number
    /// could be rewritten and still validate. Destructuring exhaustively here
    /// means adding a field to `ScoreCard` fails the build until somebody has
    /// looked at this list.
    #[test]
    fn every_score_card_field_is_accounted_for_in_the_comparison() {
        let card = ScoringModel::current().score_run(Profile::Standard, &[]);
        let darcbench_scoring::ScoreCard {
            scoring_model: _,
            reference_profile: _,
            uncalibrated: _,
            profile: _,
            total: _,
            total_is_standard: _,
            categories: _,
            facets: _,
            composites: _,
            stability_score: _,
            stability_index: _,
            stability_multiplier: _,
            uncapped_total: _,
            weak_link_applied: _,
            balance_index: _,
            efficiency_score: _,
            median_cv: _,
            instability_flags: _,
            missing_required_categories: _,
            unreferenced_metrics: _,
            sustained: _,
        } = card;
    }

    #[test]
    fn every_category_has_an_expected_module_name() {
        for category in CategoryKey::ALL {
            let name = placeholder_module_for(category);
            assert!(
                darcbench_protocol::ModuleId::new(name).is_ok(),
                "`{name}` is not a valid module id"
            );
        }
    }
}
