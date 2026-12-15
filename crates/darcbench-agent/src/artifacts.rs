//! Ownership and deletion rules for local evidence.
//!
//! An index row can identify a run, but cannot authorize a filesystem path.
//! Inspect the whole selection before deleting anything and remove only the
//! files actually inspected. A late arrival makes remove_dir fail safely.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use darcbench_protocol::RunId;
use darcbench_report::{AgentKey, Bundle};

use crate::config;
use crate::index::INDEX_FILE;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Readers and the dashboard protect the state directory against uninstall.
/// The marker is locked separately so an idle dashboard does not prevent a CLI
/// run, while runs and retention still exclude one another across processes.
pub(crate) fn state_lock(root: &Path, exclusive: bool) -> io::Result<File> {
    config::validate_state_dir_location(root).map_err(io::Error::other)?;
    let dir = File::open(root)?;
    let result = if exclusive {
        dir.try_lock()
    } else {
        dir.try_lock_shared()
    };
    result.map_err(|e| io::Error::other(format!("agent state is in use: {e}")))?;
    Ok(dir)
}

pub(crate) fn operation_lock(root: &Path) -> io::Result<File> {
    let path = root.join(config::STATE_MARKER);
    config::validate_regular_file(&path).map_err(io::Error::other)?;
    let file = File::open(path)?;
    file.try_lock().map_err(|e| {
        io::Error::other(format!(
            "another run or pruning operation owns this state: {e}"
        ))
    })?;
    Ok(file)
}

pub(crate) fn write_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = config::new_private_file(path)?;
    file.write_all(data)?;
    file.sync_all()
}

pub(crate) fn read_file(runs: &Path, id: &RunId, name: &str) -> io::Result<Vec<u8>> {
    config::validate_directory(runs, true).map_err(io::Error::other)?;
    let dir = runs.join(id.as_str());
    config::validate_directory(&dir, true).map_err(io::Error::other)?;
    let file = dir.join(name);
    config::validate_regular_file(&file).map_err(io::Error::other)?;
    fs::read(file)
}

pub(crate) fn read_bundle(runs: &Path, id: &RunId) -> io::Result<Bundle> {
    let raw = read_file(runs, id, "bundle.json")?;
    let bundle: Bundle = serde_json::from_slice(&raw)?;
    if &bundle.run.run_id != id {
        return Err(invalid(format!("run id does not match directory {id}")));
    }
    Ok(bundle)
}

pub(crate) struct RunFiles {
    dir: PathBuf,
    files: Vec<PathBuf>,
    pub(crate) bytes: u64,
}

impl RunFiles {
    pub(crate) fn inspect(runs: &Path, id: &RunId) -> io::Result<(Self, Bundle)> {
        let bundle = read_bundle(runs, id)?;
        bundle.verify_signature().map_err(io::Error::other)?;
        let dir = runs.join(id.as_str());
        let mut files = Vec::new();
        let mut bytes = 0;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            match entry.file_name().to_str() {
                Some("bundle.json" | "report.html" | "events.ndjson") => {}
                _ => {
                    return Err(invalid(format!(
                        "unexpected file in run {id}: {}",
                        path.display()
                    )))
                }
            }
            config::validate_regular_file(&path).map_err(io::Error::other)?;
            bytes += fs::symlink_metadata(&path)?.len();
            files.push(path);
        }
        // If a write fails mid-removal, keep the signed evidence until last.
        files.sort_by_key(|file| file.ends_with("bundle.json"));
        Ok((Self { dir, files, bytes }, bundle))
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        config::validate_directory(&self.dir, true).map_err(io::Error::other)?;
        for path in self.files {
            config::validate_regular_file(&path).map_err(io::Error::other)?;
            fs::remove_file(path)?;
        }
        fs::remove_dir(self.dir)
    }
}

/// A dry run applies the same ownership and completeness checks as removal.
/// No recursive deletion, including inside scratch or external session storage.
pub(crate) fn uninstall(root: &Path, confirm: bool) -> io::Result<bool> {
    if let Err(error) = fs::symlink_metadata(root) {
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error);
    }
    let _guard = state_lock(root, true)?;
    if root.join("proxy.json").try_exists()? {
        return Err(invalid(
            "a proxy receipt is present. Review proxy status and roll it back before uninstalling",
        ));
    }
    config::validate_uninstall_target(root).map_err(io::Error::other)?;
    let key = AgentKey::load(&root.join("agent.key")).map_err(io::Error::other)?;
    if root.join(INDEX_FILE).try_exists()? {
        crate::index::RunIndex::inspect_for_removal(&root.join(INDEX_FILE))
            .map_err(io::Error::other)?;
    }
    let mut plans = Vec::new();
    let runs = root.join("runs");
    if runs.try_exists()? {
        for entry in fs::read_dir(&runs)? {
            let name = entry?.file_name();
            let id = name
                .to_string_lossy()
                .parse::<RunId>()
                .map_err(io::Error::other)?;
            let (files, bundle) = RunFiles::inspect(&runs, &id)?;
            if bundle
                .signature
                .as_ref()
                .is_none_or(|sig| sig.public_key != key.public_key_b64())
            {
                return Err(invalid(format!("run {id} is signed by a different agent")));
            }
            plans.push(files);
        }
    }
    let mut empty = Vec::new();
    for name in ["scratch", "external"] {
        let path = root.join(name);
        if path.try_exists()? {
            if fs::read_dir(&path)?.next().transpose()?.is_some() {
                return Err(invalid(format!(
                    "preserve or move the remaining files under {} first",
                    path.display()
                )));
            }
            empty.push(path);
        }
    }
    if !confirm {
        return Ok(false);
    }
    for files in plans {
        files.remove()?;
    }
    if runs.try_exists()? {
        fs::remove_dir(runs)?;
    }
    for path in empty {
        fs::remove_dir(path)?;
    }
    for name in [
        "index.db-shm",
        "index.db-wal",
        "index.db-journal",
        INDEX_FILE,
        config::STATE_MARKER,
        "agent.key",
    ] {
        let path = root.join(name);
        if path.try_exists()? {
            config::validate_regular_file(&path).map_err(io::Error::other)?;
            fs::remove_file(path)?;
        }
    }
    fs::remove_dir(root)?;
    Ok(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn state() -> PathBuf {
        let parent = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        let root = parent.join("agent");
        config::prepare_state_dir(&root).unwrap();
        AgentKey::load_or_create(&root.join("agent.key")).unwrap();
        config::mark_state_dir(&root).unwrap();
        root
    }

    #[test]
    fn readers_exclude_removal_and_only_one_operation_can_hold_the_marker() {
        let root = state();
        let reader = state_lock(&root, false).unwrap();
        assert!(state_lock(&root, false).is_ok());
        assert!(uninstall(&root, true).is_err());
        let operation = operation_lock(&root).unwrap();
        assert!(operation_lock(&root).is_err());
        drop(operation);
        assert!(operation_lock(&root).is_ok());
        drop(reader);
        assert!(!uninstall(&root, false).unwrap());
        assert!(root.join("agent.key").exists());
        assert!(uninstall(&root, true).unwrap());
        assert!(!root.exists());
        fs::remove_dir(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_keyless_directory_with_an_index_name_must_not_be_adopted() {
        let parent = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
        let root = parent.join("agent");
        config::prepare_state_dir(&root).unwrap();
        let path = root.join(INDEX_FILE);
        write_new(&path, b"unrelated data").unwrap();
        assert!(config::prepare_state_dir(&root).is_err());
        assert!(!root.join("agent.key").exists());
        assert!(write_new(&path, b"replacement").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"unrelated data");
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
        fs::remove_dir(parent).unwrap();
    }

    #[test]
    fn a_foreign_sqlite_file_survives_both_migration_and_removal() {
        let root = state();
        let path = root.join(INDEX_FILE);
        config::new_private_file(&path).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA user_version=3;
                          CREATE TABLE runs(value TEXT);
                          INSERT INTO runs VALUES ('preserve');",
        )
        .unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        assert!(crate::index::RunIndex::open(path.clone()).is_err());
        assert!(uninstall(&root, false).is_err());
        assert!(uninstall(&root, true).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(&path).unwrap();
        drop(crate::index::RunIndex::open(path).unwrap());
        assert!(uninstall(&root, true).unwrap());
        fs::remove_dir(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn refuse_unmanaged_artifacts_before_any_deletion() {
        let root = state();
        for name in [
            "unrelated",
            "proxy.json",
            "scratch/extra",
            "external/report",
            "runs/other",
        ] {
            let path = root.join(name);
            config::ensure_private_directory(path.parent().unwrap()).unwrap();
            write_new(&path, b"unrelated").unwrap();
            assert!(uninstall(&root, false).is_err());
            assert!(uninstall(&root, true).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"unrelated");
            AgentKey::load(&root.join("agent.key")).unwrap();
            fs::remove_file(path).unwrap();
        }
        uninstall(&root, true).unwrap();
        fs::remove_dir(root.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_cannot_create_a_child_or_redirect_state_access() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let root = state();
        let parent = root.parent().unwrap();
        assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        let outside = parent.join("personal");
        config::create_private_directory(&outside).unwrap();
        let link = root.join("runs");
        symlink(&outside, &link).unwrap();
        assert!(config::prepare_state_dir(&link.join("child")).is_err());
        assert!(!outside.join("child").exists());
        assert!(state_lock(&root, false).is_err());
        assert!(uninstall(&root, true).is_err());
        fs::remove_file(&link).unwrap();
        uninstall(&root, true).unwrap();
        assert!(outside.exists());
        fs::remove_dir(outside).unwrap();
        fs::remove_dir(parent).unwrap();
    }
}
