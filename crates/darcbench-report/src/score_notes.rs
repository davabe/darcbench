//! Plain-language annotations shared by the HTML and terminal summaries.
//! Only use data present on the original score card. No rescoring occurs.

use darcbench_scoring::{CategoryKey, CategoryOutcome, ScoreCard};

/// Count coverage of the Standard basket separately from run completion.
pub fn coverage(card: &ScoreCard) -> String {
    let required = CategoryKey::required_for_standard_total();
    let present = required
        .iter()
        .filter(|&&key| card.category(key).is_some())
        .count();
    let mut note = format!("Standard categories {present}/{}", required.len());
    if card.total.is_some() && !card.total_is_standard {
        note.push_str(" · non-standard total");
    }
    note
}

/// A blank application score means the evidence threshold was not reached.
/// The supported use cases depend on the model that produced this card.
pub fn withheld(card: &ScoreCard) -> Option<String> {
    use darcbench_scoring::model::CompositeKey;

    if card.scoring_model != "dbs/0.3.0-dev" {
        return None;
    }
    let labels: Vec<_> = CompositeKey::ALL
        .into_iter()
        .filter(|key| !key.local_weights().is_empty())
        .filter(|key| !card.composites.iter().any(|score| score.key == *key))
        .map(CompositeKey::label)
        .collect();
    if labels.is_empty() {
        return None;
    }
    Some(format!(
        "Insufficient evidence to score {}",
        labels.join(", ")
    ))
}

/// Nominal and normalized weights describe the geometric mean before capping.
pub fn weight(card: &ScoreCard, category: &CategoryOutcome) -> String {
    if category.key == CategoryKey::Network && category.weight == 0.0 {
        return "Diagnostic only · excluded from Total, stability and cap".into();
    }
    match card.mean_weight(category.key) {
        Some(fraction) => format!(
            "nominal {:.0}% · mean weight {:.2}%",
            100.0 * category.weight,
            100.0 * fraction,
        ),
        None => "mean weight unavailable".into(),
    }
}

/// Keep a very narrow positive series distinguishable from identical values.
pub fn cv(value: f64) -> String {
    if value > 0.0 && value < 0.0001 {
        "<0.01%".to_owned()
    } else {
        format!("{:.2}%", 100.0 * value)
    }
}

/// The numeric fallback coincides with an observed 10% median CV. Only
/// the CV field distinguishes those cases in a signed card.
pub fn stability(card: &ScoreCard) -> String {
    match (card.median_cv, card.total) {
        (Some(cv), Some(_)) => format!(
            "median CV {:.2}% · factor ×{:.4}",
            100.0 * cv,
            card.stability_multiplier
        ),
        (Some(cv), None) => format!("median CV {:.2}% · no total", 100.0 * cv),
        (None, Some(_)) => format!(
            "No stability estimate · default factor ×{:.4}",
            card.stability_multiplier
        ),
        (None, None) => "No stability estimate".into(),
    }
}
