//! Exercise the same binary and archived files an operator uses.
#![allow(clippy::expect_used)] // Any I/O or decode error should fail the test.

use std::path::PathBuf;
use std::process::Command;

use darcbench_report::Bundle;
use darcbench_scoring::ScoringModel;
use serde_json::Value;

fn corpus() -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../corpus/2026-08");
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .expect("corpus")
        .map(|file| file.expect("file").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 6);
    paths
}

fn worker() -> Command {
    Command::new(env!("CARGO_BIN_EXE_darcbench-rescore"))
}

fn records(stdout: &[u8]) -> Vec<Value> {
    std::str::from_utf8(stdout)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("NDJSON"))
        .collect()
}

#[test]
fn all_six_signatures_survive_and_the_two_models_stay_separate() {
    let paths = corpus();
    let run = worker().args(&paths).output().expect("run worker");
    assert!(run.status.success());
    let rows = records(&run.stdout);
    assert_eq!(rows.len(), paths.len());
    for (row, path) in rows.iter().zip(paths) {
        let bundle: Bundle =
            serde_json::from_slice(&std::fs::read(path).expect("file")).expect("bundle");
        bundle.verify_signature().expect("original signature");
        assert_eq!(row["bundle_digest"], bundle.digest().expect("digest"));
        assert_eq!(row["source_state"], "partial");
        assert_eq!(row["verification_scope"], "bundle_only");
        assert_eq!(
            row["validator_version"],
            darcbench_report::validate::VALIDATOR_VERSION
        );
        assert_eq!(
            row["original"],
            serde_json::to_value(&bundle.scores).expect("original")
        );
        assert_eq!(
            row["rescored"],
            serde_json::to_value(
                ScoringModel::current().score_run(bundle.run.profile, &bundle.modules)
            )
            .expect("target")
        );
        let (sampled, summary_only) = if bundle.run.profile == darcbench_protocol::Profile::Quick {
            (31, 2)
        } else {
            (40, 7)
        };
        assert_eq!(row["sampled_metrics"], sampled);
        assert_eq!(row["summary_only_metrics"], summary_only);
        let evidence = darcbench_report::verify_offline(&bundle)
            .evidence
            .expect("evidence");
        assert_eq!(row["cpu_allocation_gaps"], evidence.cpu_allocation_gaps);
        assert_eq!(row["system_inventory_gaps"], evidence.system_inventory_gaps);
        assert_eq!(
            row["unresolved_storage_targets"],
            evidence.unresolved_storage_targets
        );
        assert_eq!(
            row["undersampled_storage_tails"],
            evidence.undersampled_storage_tails
        );
        assert_eq!(
            row["unresolved_storage_tails"],
            evidence.unresolved_storage_tails
        );
        assert_eq!(
            row["unresolved_cache_latencies"],
            evidence.unresolved_cache_latencies
        );
        assert_eq!(
            row["unresolved_network_paths"],
            evidence.unresolved_network_paths
        );
        assert_eq!(
            row["unresolved_web_latencies"],
            evidence.unresolved_web_latencies
        );
        assert_eq!(
            row["empty_web_capacity_windows"],
            evidence.empty_web_capacity_windows
        );
        assert!(row.get("environment").is_none());
    }
}

#[test]
fn bad_inputs_keep_their_place_and_do_not_stop_the_batch() {
    let paths = corpus();
    let run = worker()
        .args(["does-not-exist", "Cargo.toml"])
        .arg(&paths[0])
        .arg(&paths[0])
        .output()
        .expect("worker");
    assert_eq!(run.status.code(), Some(3));
    let rows = records(&run.stdout);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["error"]["code"], "unreadable");
    assert_eq!(rows[1]["error"]["code"], "malformed");
    assert!(rows[1].get("rescored").is_none());
    assert_eq!(rows[2]["input"], 3);
    assert_eq!(rows[2]["status"], "rescored");
    assert_eq!(rows[2]["bundle_digest"], rows[3]["bundle_digest"]);
    assert_eq!(rows[2]["rescored"], rows[3]["rescored"]);
}

#[test]
fn explicit_model_is_respected_or_refused_before_any_output() {
    let path = &corpus()[0];
    let run = worker()
        .args(["--model", "dbs/0.1.0-dev"])
        .arg(path)
        .output()
        .expect("run");
    assert!(run.status.success());
    let row = &records(&run.stdout)[0];
    assert_eq!(row["rescored"]["scoring_model"], "dbs/0.1.0-dev");
    let bad = worker()
        .args(["--model", "dbs/unknown"])
        .arg(path)
        .output()
        .expect("run");
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());
}

#[test]
fn portable_snapshot_does_not_drop_rejections_or_include_host_fields() {
    let run = worker()
        .arg("--html")
        .arg(&corpus()[0])
        .arg(&corpus()[0])
        .arg("does-not-exist")
        .output()
        .expect("snapshot");
    assert_eq!(run.status.code(), Some(3));
    let html = String::from_utf8(run.stdout).expect("HTML");
    assert!(html.contains("darcbench") || html.contains("DARC//BENCH"));
    assert!(html.contains("unreadable"));
    assert!(html.contains("dbs/0.1.0-dev"));
    assert!(!html.contains("hostname"));
    assert!(!html.contains("does-not-exist"));
    assert!(!html.contains("public_key"));
    assert!(html.contains("script-src 'sha256-"));
    let data = html
        .split_once(r#"<script id="data" type="application/json">"#)
        .expect("data island")
        .1
        .split_once("</script>")
        .expect("data end")
        .0;
    let rows: Vec<Value> = serde_json::from_str(data).expect("snapshot rows");
    assert_eq!(rows.len(), 3);
    for (i, status) in ["processed", "duplicate", "rejected"].iter().enumerate() {
        assert_eq!(rows[i]["input"], i + 1);
        assert_eq!(rows[i]["status"], *status);
        assert!(rows[i].get("digest").is_none());
    }
    assert_eq!(rows[1]["id"], rows[0]["id"]);
    assert!(rows[1].get("b").is_none());
}
