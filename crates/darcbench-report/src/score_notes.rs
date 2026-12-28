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
    format!("Standard categories {present}/{}", required.len())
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
