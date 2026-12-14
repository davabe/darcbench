//! Self-contained, offline report shared by the CLI and team export.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn card(c: &Value) -> Value {
    let categories: Vec<_> = c["categories"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| json!({"key":item["key"],"score":item["score"],"count":item["metric_count"]}))
        .collect();
    json!({"total":c["total"], "model":c["scoring_model"],"categories":categories,
        "uncalibrated":c["uncalibrated"],"profile":c["profile"]})
}

/// Project successful jobs onto the few fields needed by the view. Never embed
/// a raw bundle, credentials, module context or free-form warnings in the page.
pub fn snapshot(rows: &[Value]) -> String {
    let data: Vec<_> = rows
        .iter()
        .map(|r| {
            let result = &r["result"];
            if !result.is_object() {
                return json!({"id":r["run_id"],"status":r["status"],"error":r["error"]["code"]});
            }
            json!({"id":result["run_id"],"started":result["started_at"],"status":"processed","state":result["source_state"],
            "a":card(&result["original"]),"b":card(&result["rescored"]),
            "sampled":result["sampled_metrics"],"summaries":result["summary_only_metrics"]})
        })
        .collect();
    let js = include_str!("../view/history.js");
    let hash = STANDARD.encode(Sha256::digest(js.as_bytes()));
    include_str!("../view/history.html")
        .replace("@@CSS@@", include_str!("../view/history.css"))
        .replace(
            "@@LICENSE@@",
            include_str!("../view/BarlowCondensed-LICENSE.txt"),
        )
        .replace(
            "@@FONT@@",
            &STANDARD.encode(include_bytes!("../view/BarlowCondensed-Bold.woff2")),
        )
        .replace("@@HASH@@", &hash)
        .replace("@@JS@@", js)
        .replace(
            "@@DATA@@",
            &Value::Array(data).to_string().replace('<', "\\u003c"),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_cannot_escape_the_data_element() {
        let html =
            snapshot(&[json!({"run_id":"</script><script>bad()</script>", "token":"SECRET"})]);
        assert!(!html.contains("<script>bad()"));
        assert!(!html.contains("SECRET"));
        assert!(!html.contains("@@"));
    }
}
