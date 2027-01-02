//! Run through scripts/check-private.sh to supply a disposable PostgreSQL
//! cluster. No benchmark workload, production credentials or network access.
#![allow(clippy::expect_used)]
use darcbench_report::{AgentKey, Bundle};
use std::{fs, path::PathBuf, process::Command};

#[test]
#[ignore = "requires the dedicated temporary cluster in scripts/check-private.sh"]
fn private_history() {
    let root = PathBuf::from(std::env::var_os("DARC_TEST_ROOT").expect("temporary root"));
    let key = AgentKey::load_or_create(&root.join("agent/agent.key")).expect("test identity");
    let mut fixture: Bundle = serde_json::from_str(include_str!(
        "../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json"
    ))
    .expect("archive");
    for name in ["large", "small", "invalid", "conflict"] {
        if name != "conflict" {
            fixture.run.run_id = darcbench_protocol::RunId::try_new().expect("test id");
        }
        fixture.modules[0].context.insert(
            "test_payload".into(),
            "x".repeat(if name == "large" { 550_000 } else { 3 }).into(),
        );
        if name == "invalid" {
            fixture.scores.total = Some(1.0);
        }
        if name == "conflict" {
            fixture.scores.total = Some(2.0);
        }
        fixture.sign(&key).expect("fixture signature");
        fs::write(
            root.join(name),
            serde_json::to_vec(&fixture).expect("test bytes"),
        )
        .expect("file");
    }
    // Sign an old diagnostic using the test installation key.
    let mut old: Bundle =
        serde_json::from_slice(&fs::read(root.join("small")).expect("small file"))
            .expect("small fixture");
    old.modules[0].module.id = darcbench_protocol::ModuleId::new("database.cache").expect("id");
    old.modules[0].error = Some("nothing was measured. It said: private-marker".into());
    old.sign(&key).expect("legacy diagnostic signature");
    fs::write(
        root.join("private-diagnostic"),
        serde_json::to_vec(&old).expect("legacy diagnostic JSON"),
    )
    .expect("legacy diagnostic file");
    let status = Command::new("python3")
        .arg("-I")
        .arg("tests/private.py")
        .env("DARC_CONTROL", env!("CARGO_BIN_EXE_darcbench-control"))
        .env("DARC_RESCORE", env!("CARGO_BIN_EXE_darcbench-rescore"))
        .status()
        .expect("python");
    assert!(status.success());
}
