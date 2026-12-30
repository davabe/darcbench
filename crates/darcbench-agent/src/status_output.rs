//! Compact status JSON. Keep the established field order and select only
//! public summary fields. A long history must not require a second copy as
//! a JSON value tree or a complete output string.

use crate::{artifacts::Interrupted, index::IndexedRun};
use serde::{Serialize, Serializer};

#[derive(Serialize)]
pub(crate) struct StatusOutput<'a> {
    pub(crate) history_checked: bool,
    /// Unknown while another process holds an exclusive operation.
    pub(crate) interrupted: Option<&'a [Interrupted]>,
    #[serde(serialize_with = "rows")]
    pub(crate) runs: &'a [IndexedRun],
    pub(crate) state_busy: bool,
}

fn rows<S: Serializer>(runs: &[IndexedRun], serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Row<'a> {
        build_profile: &'a str,
        bundle_digest: &'a str,
        cycle_target_minutes: Option<u32>,
        duration_ms: u64,
        environment_digest: &'a str,
        finished_at: &'a darcbench_protocol::Timestamp,
        modules: &'a [String],
        profile: &'a str,
        result_state: darcbench_protocol::ResultState,
        run_id: &'a str,
        run_state: &'a str,
        scoring_model: &'a str,
        total_is_standard: bool,
        total_score: Option<f64>,
        uncalibrated: bool,
        workload_profile: Option<&'a str>,
    }
    serializer.collect_seq(runs.iter().map(|run| Row {
        build_profile: &run.build_profile,
        bundle_digest: &run.bundle_digest,
        cycle_target_minutes: run.cycle_target_minutes,
        duration_ms: run.duration_ms,
        environment_digest: &run.environment_digest,
        finished_at: &run.finished_at,
        modules: &run.modules,
        profile: &run.profile,
        result_state: run.result_state,
        run_id: &run.run_id,
        run_state: &run.run_state,
        scoring_model: &run.scoring_model,
        total_is_standard: run.total_is_standard,
        total_score: run.total_score,
        uncalibrated: run.uncalibrated,
        workload_profile: run.workload_profile.as_deref(),
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::index::RunIndex;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    #[test]
    fn paths_remain_distinguishable_with_invalid_bytes_and_terminal_controls() {
        let original = Path::new(std::ffi::OsStr::from_bytes(b"/a/\xff\x1b\n"));
        let unicode = Path::new("/a/\u{fffd}\x1b\n");
        assert_eq!(original.to_string_lossy(), unicode.to_string_lossy());
        assert_ne!(
            crate::cli::path_label(original),
            crate::cli::path_label(unicode)
        );
        for path in [original, unicode] {
            assert!(!crate::cli::path_label(path).chars().any(char::is_control));
        }
        let ordinary = Path::new("/a/niño en órbita");
        assert_eq!(crate::cli::path_label(ordinary), ordinary.to_str().unwrap());
        let interrupted = [Interrupted {
            run_id: "run_00000000000000000000000000000001".into(),
            stage: "measuring",
            paths: vec![PathBuf::from(original), PathBuf::from(unicode)],
            container_labels: vec![],
        }];
        let output = StatusOutput {
            interrupted: Some(&interrupted),
            history_checked: true,
            runs: &[],
            state_busy: false,
        };
        let doc = serde_json::to_value(output).unwrap();
        let paths = &doc["interrupted"][0]["paths"];
        assert_eq!(paths[0]["unix_bytes_hex"], "2f612fff1b0a");
        assert_eq!(paths[1], unicode.to_str().unwrap());
        assert!(doc["interrupted"][0].get("container_labels").is_none());
    }

    #[test]
    fn status_preserves_the_compact_public_shape_and_omits_private_columns() {
        let bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json"
        ))
        .unwrap();
        let index = RunIndex::in_memory().unwrap();
        index.record(&bundle, None).unwrap();
        let runs = index.list(20).unwrap();
        let run = &runs[0];
        let expected = serde_json::json!({
            "runs": [{
                "run_id": run.run_id,
                "profile": run.profile,
                "workload_profile": run.workload_profile,
                "cycle_target_minutes": run.cycle_target_minutes,
                "run_state": run.run_state,
                "uncalibrated": run.uncalibrated,
                "build_profile": run.build_profile,
                "finished_at": run.finished_at,
                "duration_ms": run.duration_ms,
                "total_score": run.total_score,
                "total_is_standard": run.total_is_standard,
                "result_state": run.result_state,
                "scoring_model": run.scoring_model,
                "environment_digest": run.environment_digest,
                "bundle_digest": run.bundle_digest,
                "modules": run.modules,
            }],
            "history_checked": false,
            "interrupted": null,
            "state_busy": true,
        });
        let output = StatusOutput {
            interrupted: None,
            history_checked: false,
            runs: &runs,
            state_busy: true,
        };
        assert_eq!(
            serde_json::to_vec(&output).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    }
}
