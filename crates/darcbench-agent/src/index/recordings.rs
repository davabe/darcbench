//! Feed one authenticated side at a time to the shared comparison policy.
//! External directories are read-only inputs. No cache, state or signing key
//! belongs to the comparison, even if other files are present.

use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;

use darcbench_protocol::RunId;
use darcbench_report::{event_log::verify_recording, Bundle, ValidationOutcome};
use rustix::fs::{fstat, open, openat, statat, AtFlags, FileType, Mode, OFlags};

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub(crate) struct RecordingInfo {
    pub(crate) bundle_digest: String,
    pub(crate) events: usize,
    pub(crate) telemetry_recomputed: bool,
}

pub(super) struct CheckedRun {
    pub(super) bundle: Bundle,
    pub(super) validation: ValidationOutcome,
    pub(super) recording: Option<RecordingInfo>,
}

pub(super) enum Source<'a> {
    Saved(&'a Path, &'a RunId),
    Recording(&'a Path),
}

impl Source<'_> {
    pub(super) fn read(self, side: &str) -> io::Result<Option<CheckedRun>> {
        match self {
            Self::Saved(runs, id) => {
                if !runs.join(id.as_str()).try_exists()? {
                    return Ok(None);
                }
                let bundle = crate::artifacts::read_bundle(runs, id)?;
                let validation = darcbench_report::verify_offline(&bundle);
                Ok(Some(CheckedRun {
                    bundle,
                    validation,
                    recording: None,
                }))
            }
            Self::Recording(dir) => read_recording(dir, side).map(Some),
        }
    }
}

// Pin the directory across both opens and reject links or special files,
// including a FIFO that would otherwise block a non-interactive command.
fn evidence_file(directory: &File, name: &str) -> io::Result<File> {
    let before = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile {
        return Err(io::Error::other("expected a regular file"));
    }
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    let file = File::from(openat(directory, name, flags, Mode::empty())?);
    let after = fstat(&file)?;
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino) {
        return Err(io::Error::other("recording changed while opening"));
    }
    Ok(file)
}

fn read_recording(dir: &Path, side: &str) -> io::Result<CheckedRun> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = File::from(
        open(dir.components().as_path(), flags, Mode::empty()).map_err(|e| {
            io::Error::other(format!("cannot open {side} recording directory ({e})"))
        })?,
    );
    let file = |name| {
        evidence_file(&directory, name)
            .map_err(|e| io::Error::other(format!("cannot open {side} {name} ({e})")))
    };
    let bundle_file = file("bundle.json")?;
    let log_file = file("events.ndjson")?;
    let bundle = Bundle::from_json_file(bundle_file)
        .map_err(|_| io::Error::other(format!("cannot decode {side} bundle.json")))?;
    let (validation, result) = verify_recording(&bundle, BufReader::new(log_file));
    let log =
        result.map_err(|e| io::Error::other(format!("cannot verify {side} recording ({e})")))?;
    Ok(CheckedRun {
        bundle,
        validation,
        recording: Some(RecordingInfo {
            bundle_digest: log.bundle_digest,
            events: log.events,
            telemetry_recomputed: log.telemetry_recomputed,
        }),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::index::{ComparisonScope, RunIndex};
    use crate::runner::RunManager;
    use darcbench_report::AgentKey;
    use std::fs;
    use std::sync::Arc;

    fn manager(root: &Path) -> RunManager {
        crate::config::prepare_state_dir(root).unwrap();
        let key = AgentKey::load_or_create(&root.join("agent.key")).unwrap();
        crate::config::mark_state_dir(root).unwrap();
        RunManager::new(root.to_owned(), Arc::new(key))
    }

    #[tokio::test]
    async fn verified_exports_use_the_saved_policy_without_promoting_a_rejected_run() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        let local = manager(&root);
        let first = local.publish_short_window().await;
        let second = local.publish_short_window().await;
        let runs = root.join("runs");
        let a = runs.join(first.as_str());
        let b = runs.join(second.as_str());
        for scope in [ComparisonScope::SameHost, ComparisonScope::CrossHost] {
            let saved = RunIndex::compare_saved_with_scope(&runs, &first, &second, scope)
                .unwrap()
                .unwrap();
            let mut pair = RunIndex::compare_recordings(&a, &b, scope).unwrap();
            assert!(!pair.comparable);
            assert_eq!(pair.recordings.len(), 2);
            for (side, path) in [("baseline", &a), ("candidate", &b)] {
                let log = fs::read_to_string(path.join("events.ndjson")).unwrap();
                let proof = &pair.recordings[side];
                assert_eq!(proof.events, log.lines().count());
                assert!(!proof.bundle_digest.is_empty());
            }
            pair.recordings.clear();
            assert_eq!(pair, saved);
        }
        drop(local);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn both_event_files_must_belong_to_distinct_authenticated_runs() {
        let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        fs::create_dir(&root).unwrap();
        let copy = async |name: &str| {
            let state = root.join(name);
            let source = manager(&state);
            let id = source.publish_short_window().await;
            let recorded = state.join("runs").join(id.as_str());
            let export = root.join(format!("copy of {name}"));
            fs::create_dir(&export).unwrap();
            for filename in ["bundle.json", "events.ndjson"] {
                fs::copy(recorded.join(filename), export.join(filename)).unwrap();
            }
            drop(source);
            fs::remove_dir_all(state).unwrap();
            export
        };
        let a = copy("one").await;
        let b = copy("two").await;
        let compare = |left: &Path, right: &Path| {
            RunIndex::compare_recordings(left, right, ComparisonScope::CrossHost)
        };
        compare(&a, &b).unwrap();
        assert!(compare(&a, &a)
            .unwrap_err()
            .to_string()
            .contains("distinct signed run IDs"));
        let events = b.join("events.ndjson");
        let original = fs::read(&events).unwrap();
        fs::copy(a.join("events.ndjson"), &events).unwrap();
        assert!(compare(&a, &b)
            .unwrap_err()
            .to_string()
            .contains("candidate"));
        fs::write(&events, &original[..original.len() / 2]).unwrap();
        assert!(compare(&b, &a)
            .unwrap_err()
            .to_string()
            .contains("baseline"));
        fs::write(&events, [original.as_slice(), b"{}\n"].concat()).unwrap();
        assert!(compare(&a, &b).is_err());
        fs::write(&events, &original).unwrap();
        fs::copy(a.join("bundle.json"), b.join("bundle.json")).unwrap();
        assert!(compare(&a, &b)
            .unwrap_err()
            .to_string()
            .contains("cannot verify candidate"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_inputs_refuse_links_and_special_files_before_decoding() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        fs::create_dir(&dir).unwrap();
        let link = dir.join("alias");
        symlink(&dir, &link).unwrap();
        let error = |path: &Path| read_recording(path, "baseline").err().unwrap().to_string();
        assert!(error(&link).contains("directory"));
        assert!(error(&link.join("")).contains("directory"));
        let bundle = dir.join("bundle.json");
        fs::write(&bundle, b"{}").unwrap();
        let events = dir.join("events.ndjson");
        assert!(error(&dir).contains("events.ndjson"));
        symlink(&bundle, &events).unwrap();
        assert!(error(&dir).contains("regular file"));
        fs::remove_file(&events).unwrap();
        rustix::fs::mkfifoat(rustix::fs::CWD, &events, Mode::RUSR | Mode::WUSR).unwrap();
        assert!(error(&dir).contains("regular file"));
        fs::remove_file(&bundle).unwrap();
        symlink(&events, &bundle).unwrap();
        assert!(error(&dir).contains("bundle.json"));
        fs::remove_dir_all(dir).unwrap();
    }
}
