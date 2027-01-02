//! Self-contained, offline report shared by the CLI and team export.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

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
    // PostgreSQL enforces unique team/run pairs. A local batch can repeat
    // the same input or contain two independently signed claims for one ID.
    // Decide before projecting any cards so input order cannot resolve a
    // conflict. The digest stays out of the exported document.
    let mut identities = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        let result = &row["result"];
        if let Some(id) = result["run_id"].as_str() {
            let digest = result["bundle_digest"].as_str();
            let first = identities.entry(id).or_insert(Some((index, digest)));
            if let Some((prior, original)) = first {
                if *prior != index && (digest.is_none() || *original != digest) {
                    *first = None;
                }
            }
        }
    }
    let data: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(index, r)| {
            let result = &r["result"];
            let input = r["input"].as_u64();
            if !result.is_object() {
                return json!({"input":input,"id":r["run_id"],"status":r["status"],"error":r["error"]["code"]});
            }
            if let Some(id) = result["run_id"].as_str() {
                let Some((first, _)) = identities[id] else {
                    return json!({"input":input,"id":id,"status":"conflict","error":"different_bundles"});
                };
                if first != index {
                    return json!({"input":input,"id":id,"status":"duplicate","error":"repeated_run"});
                }
            }
            json!({"input":input,"id":result["run_id"],"started":result["started_at"],"status":"processed","state":result["source_state"],
            "validator":result["validator_version"],
            "a":card(&result["original"]),"b":card(&result["rescored"]),
            "sampled":result["sampled_metrics"],"summaries":result["summary_only_metrics"],
            "checked":result["contract_checked_modules"],"unknown":result["unknown_contract_modules"],
            "unverified":result["missing_comparability_records"],
            "changed":result["changed_comparability_modules"],
            "cpuAllocationGaps":result["cpu_allocation_gaps"],
            "systemInventoryGaps":result["system_inventory_gaps"],
            "storageTargets":result["unresolved_storage_targets"],
            "shortStorageTails":result["undersampled_storage_tails"],
            "storageTails":result["unresolved_storage_tails"],
            "cacheLatencies":result["unresolved_cache_latencies"],
            "networkPaths":result["unresolved_network_paths"],
            "idleWebWindows":result["empty_web_capacity_windows"],
            "webLatencies":result["unresolved_web_latencies"],
            "incomplete":result["incomplete_modules"],"unattempted":result["unattempted_modules"]})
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
    fn project_contract_coverage_without_assuming_older_jobs_checked_every_module() {
        let html = snapshot(&[
            json!({"result":{"contract_checked_modules":4, "unknown_contract_modules":1,
                "unresolved_storage_tails":0, "unresolved_cache_latencies":2, "unresolved_network_paths":7,
                "empty_web_capacity_windows":5, "unresolved_web_latencies":2,
                "changed_comparability_modules":1, "cpu_allocation_gaps":2,
                "system_inventory_gaps":3,
                "unresolved_storage_targets":3, "undersampled_storage_tails":1,
                "incomplete_modules":2, "unattempted_modules":3, "environment":"SECRET"}}),
            json!({"result":{"sampled_metrics":5}}),
        ]);
        for (key, count) in [
            ("checked", 4),
            ("unknown", 1),
            ("changed", 1),
            ("cpuAllocationGaps", 2),
            ("systemInventoryGaps", 3),
            ("storageTargets", 3),
            ("shortStorageTails", 1),
            ("storageTails", 0),
            ("cacheLatencies", 2),
            ("networkPaths", 7),
            ("idleWebWindows", 5),
            ("webLatencies", 2),
            ("incomplete", 2),
            ("unattempted", 3),
        ] {
            assert!(html.contains(&format!("\"{key}\":{count}")));
            assert!(html.contains(&format!("\"{key}\":null")));
        }
        assert!(!html.contains("SECRET"));
    }

    #[test]
    fn a_conflicting_id_cannot_win_by_input_order() {
        let same_id =
            |n, digest| json!({"input":n, "result":{"run_id":"same", "bundle_digest":digest}});
        let html = snapshot(&[
            same_id(1, "secret-digest-A"),
            same_id(2, "secret-digest-A"),
            same_id(3, "secret-digest-B"),
        ]);
        assert_eq!(html.matches(r#""status":"conflict""#).count(), 3);
        assert!(!html.contains("secret-digest"));
        assert!(!html.contains(r#""status":"processed""#));
    }

    #[test]
    fn markup_cannot_escape_the_data_element() {
        let html =
            snapshot(&[json!({"run_id":"</script><script>bad()</script>", "token":"SECRET"})]);
        assert!(!html.contains("<script>bad()"));
        assert!(!html.contains("SECRET"));
        assert!(!html.contains("@@"));
    }
}
