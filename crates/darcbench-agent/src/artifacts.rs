//! Ownership and deletion rules for local evidence.
//!
//! An index row can identify a run, but cannot authorize a filesystem path.
//! Inspect the whole selection before deleting anything and remove only the
//! files actually inspected. A late arrival makes remove_dir fail safely.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use darcbench_protocol::RunId;
use darcbench_report::{AgentKey, AuthenticatedBundle, Bundle};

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
    marker_lock(root, true)
}

/// Share the marker only for the expensive work of opening a saved result.
/// A run or prune can then use the same exclusion across agent processes.
pub(crate) fn history_lock(root: &Path) -> io::Result<File> {
    marker_lock(root, false)
}

/// Older archives and a copy containing only runs can be read without
/// creating managed state. An existing marker must be a regular file.
pub(crate) fn archive_lock(root: &Path) -> io::Result<Option<File>> {
    match fs::symlink_metadata(root.join(config::STATE_MARKER)) {
        Ok(_) => history_lock(root).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn marker_lock(root: &Path, exclusive: bool) -> io::Result<File> {
    let path = root.join(config::STATE_MARKER);
    config::validate_regular_file(&path).map_err(io::Error::other)?;
    let file = File::open(path)?;
    let result = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    result.map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "a run, history read or pruning operation owns this state",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    Ok(file)
}

pub(crate) fn write_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = config::new_private_file(path)?;
    file.write_all(data)?;
    file.sync_all()
}

/// An optional export is outside the managed layout. Pin the destination
/// directory before the workload, without reserving an empty output file.
pub(crate) struct Export<'a> {
    directory: File,
    parent: PathBuf,
    name: &'a std::ffi::OsStr,
}

impl<'a> Export<'a> {
    pub(crate) fn plan(root: &Path, path: &'a Path) -> io::Result<Self> {
        use rustix::fs::{open, Mode, OFlags};

        let name = path
            .file_name()
            .filter(|name| {
                path.as_os_str()
                    .as_encoded_bytes()
                    .ends_with(name.as_encoded_bytes())
            })
            .ok_or_else(|| invalid("expected a new file name"))?;
        match fs::symlink_metadata(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "refusing to overwrite an existing path",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // Canonicalise the existing parent only. The final component must
        // stay absent. Bare relative file names use the working directory.
        let parent = fs::canonicalize(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        if parent.starts_with(root) || parent.join(name) == root {
            return Err(invalid(
                "the export must be outside the agent state directory",
            ));
        }
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let directory = File::from(open(&parent, flags, Mode::empty())?);
        let export = Self {
            directory,
            parent,
            name,
        };
        export.check_parent()?;
        Ok(export)
    }

    fn check_parent(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let pinned = self.directory.metadata()?;
        let current = fs::symlink_metadata(&self.parent)?;
        if !current.is_dir()
            || pinned.dev() != current.dev()
            || pinned.ino() != current.ino()
            || fs::canonicalize(&self.parent)? != self.parent
        {
            return Err(invalid("export directory changed"));
        }
        Ok(())
    }

    pub(crate) fn write_json(self, value: &impl serde::Serialize) -> io::Result<()> {
        use rustix::fs::{openat, Mode, OFlags};
        // Check that the bundle can be encoded before creating the destination.
        // Unlinking a failed export by name could remove a replacement file.
        serde_json::to_writer(io::sink(), value)?;
        self.check_parent()?;
        let file = File::from(openat(
            &self.directory,
            self.name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let mut writer = io::BufWriter::new(file);
        serde_json::to_writer_pretty(&mut writer, value)?;
        writer.flush()?;
        writer.get_ref().sync_all()
    }
}

/// Check the path without reading potentially large evidence files.
pub(crate) fn bundle_metadata(runs: &Path, id: &RunId) -> Option<fs::Metadata> {
    config::validate_directory(runs, true).ok()?;
    let dir = runs.join(id.as_str());
    config::validate_directory(&dir, true).ok()?;
    config::regular_file_metadata(&dir.join("bundle.json")).ok()
}

/// Pin the checked file so a replay can read it incrementally.
pub(crate) fn open_file(runs: &Path, id: &RunId, name: &str) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    config::validate_directory(runs, true).map_err(io::Error::other)?;
    let dir = runs.join(id.as_str());
    config::validate_directory(&dir, true).map_err(io::Error::other)?;
    let path = dir.join(name);
    let checked = config::regular_file_metadata(&path).map_err(io::Error::other)?;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
    let file = File::from(open(&path, flags, Mode::empty())?);
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != (checked.dev(), checked.ino()) {
        return Err(invalid("run file changed while opening"));
    }
    Ok(file)
}

pub(crate) fn read_bundle(runs: &Path, id: &RunId) -> io::Result<Bundle> {
    let bundle = Bundle::from_json_file(open_file(runs, id, "bundle.json")?)?;
    if &bundle.run.run_id != id {
        return Err(invalid(format!("run id does not match directory {id}")));
    }
    Ok(bundle)
}

pub(crate) fn read_signed_bundle(runs: &Path, id: &RunId) -> io::Result<AuthenticatedBundle> {
    AuthenticatedBundle::try_from(read_bundle(runs, id)?)
        .map_err(|_| invalid("the stored result has an invalid signature"))
}

pub(crate) struct RunFiles {
    dir: PathBuf,
    files: Vec<PathBuf>,
    pub(crate) bytes: u64,
}

impl RunFiles {
    pub(crate) fn inspect(runs: &Path, id: &RunId) -> io::Result<(Self, Bundle)> {
        let bundle = read_signed_bundle(runs, id)?;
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
        Ok((Self { dir, files, bytes }, bundle.into_inner()))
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

/// Unix permits arbitrary non-NUL bytes in paths. A lossy replacement
/// could point at a different file when the operator recovers a run.
pub(crate) fn json_path(path: &Path) -> serde_json::Value {
    use std::os::unix::ffi::OsStrExt;
    match path.to_str() {
        Some(text) => text.into(),
        None => serde_json::json!({"unix_bytes_hex": hex::encode(path.as_os_str().as_bytes())}),
    }
}

fn json_paths<S: serde::Serializer>(paths: &[PathBuf], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(paths.iter().map(|path| json_path(path)))
}

/// Work left behind by a process that stopped before committing its result.
///
/// Nothing here is evidence. The signed bundle appears with one rename, so
/// a directory in this list never reached that point.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct Interrupted {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) container_labels: Vec<String>,
    #[serde(serialize_with = "json_paths")]
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) run_id: String,
    /// `measuring` or `committing`, whichever the leftovers prove.
    pub(crate) stage: &'static str,
}

fn partial_run_id(name: &str) -> Option<RunId> {
    name.strip_prefix('.')?
        .strip_suffix(".partial")?
        .parse()
        .ok()
}

fn leftovers(root: &Path, inspect_markers: bool) -> io::Result<Vec<Interrupted>> {
    let runs = root.join("runs");
    let mut found: std::collections::BTreeMap<String, Interrupted> = Default::default();
    // Commits first. A partial commit is the later stage of the same run.
    for (dir, stage) in [
        (runs.clone(), "committing"),
        (root.join("scratch"), "measuring"),
    ] {
        if !dir.try_exists()? {
            continue;
        }
        config::validate_directory(&dir, true).map_err(io::Error::other)?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let id = if stage == "committing" {
                partial_run_id(&name)
            } else {
                name.parse::<RunId>().ok()
            };
            let Some(id) = id else { continue };
            // A completed run can retain a scratch directory it failed to
            // empty. Its result is safe and it was not interrupted.
            if runs.join(id.as_str()).try_exists()? {
                continue;
            }
            let record = found.entry(id.to_string()).or_insert_with(|| Interrupted {
                run_id: id.to_string(),
                stage,
                paths: Vec::new(),
                container_labels: Vec::new(),
            });
            record.paths.push(entry.path());
            if inspect_markers && stage == "measuring" && entry.file_type()?.is_dir() {
                config::validate_directory(&entry.path(), true).map_err(io::Error::other)?;
                let children = match fs::read_dir(entry.path()) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    result => result?,
                };
                for file in children {
                    let file = file?;
                    let Ok(name) = file.file_name().into_string() else {
                        continue;
                    };
                    if darcbench_modules::container::recovery_label(&name).is_some()
                        && file.file_type()?.is_file()
                    {
                        record.container_labels.push(name);
                    }
                }
                record.container_labels.sort();
            }
        }
    }
    Ok(found.into_values().collect())
}

/// Runs that stopped without a result. `None` when another process owns the
/// operation lock, because its live run looks exactly like an abandoned one.
///
/// A shared history reader already excludes all changes to these markers.
/// The second read must coexist with a status or dashboard startup lease.
pub(crate) fn interrupted(root: &Path) -> io::Result<Option<Vec<Interrupted>>> {
    let before = leftovers(root, false)?;
    if before.is_empty() {
        return Ok(Some(before));
    }
    let _read = match history_lock(root) {
        Ok(guard) => guard,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        // An old state directory with no operation marker cannot attest
        // whether a leftover still belongs to an active process.
        Err(_) if !root.join(config::STATE_MARKER).try_exists()? => return Ok(None),
        Err(e) => return Err(e),
    };
    // Inspect marker files only while holding the lock. A run listed
    // above may have completed and retired its scratch directory.
    let after = leftovers(root, true)?;
    Ok(Some(
        after
            .into_iter()
            .filter(|run| before.iter().any(|old| old.run_id == run.run_id))
            .collect(),
    ))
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
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if partial_run_id(&name).is_some() {
                return Err(invalid(format!(
                    "an interrupted run left an incomplete result. Inspect and move {} first",
                    entry.path().display()
                )));
            }
            let id = name.parse::<RunId>().map_err(io::Error::other)?;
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
    fn exports_refuse_managed_directories_and_preserve_their_layout() {
        use std::os::unix::fs::symlink;
        let root = state();
        let parent = root.parent().unwrap();
        let runs = root.join("runs");
        config::create_private_directory(&runs).unwrap();
        let alias = parent.join("alias");
        symlink(&root, &alias).unwrap();
        for path in [
            root.join("out.json"),
            runs.join("extra"),
            alias.join("out.json"),
            alias.join("runs/../out.json"),
            parent.join("missing/out.json"),
            parent.join("invalid/"),
            parent.join("invalid/."),
        ] {
            assert!(Export::plan(&root, &path).is_err(), "{path:?}");
        }
        fs::remove_file(alias).unwrap();
        config::validate_state_dir_location(&root).unwrap();
        assert!(uninstall(&root, true).unwrap());
        fs::remove_dir(parent).unwrap();
    }

    #[test]
    fn exports_remain_exclusive_and_refuse_a_replaced_directory() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let root = state();
        let parent = root.parent().unwrap();
        let dir = parent.join("exports");
        config::create_private_directory(&dir).unwrap();
        let path = dir.join("out.json");
        let export = Export::plan(&root, &path).unwrap();
        assert!(!path.exists());
        let old = parent.join("old");
        fs::rename(&dir, &old).unwrap();
        symlink(&root, &dir).unwrap();
        assert!(export.write_json(&true).is_err());
        assert!(!root.join("out.json").exists());
        assert!(!old.join("out.json").exists());
        fs::remove_file(&dir).unwrap();
        fs::rename(&old, &dir).unwrap();
        let export = Export::plan(&root, &path).unwrap();
        symlink(root.join("absent"), &path).unwrap();
        assert!(Export::plan(&root, &path).is_err());
        assert!(export.write_json(&true).is_err());
        assert!(path.is_symlink());
        fs::remove_file(&path).unwrap();
        Export::plan(&root, &path)
            .unwrap()
            .write_json(&true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"true");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o077, 0);
        assert!(Export::plan(&root, &path).is_err());
        assert!(uninstall(&root, true).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"true");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
        fs::remove_dir(parent).unwrap();
    }

    #[test]
    fn exports_match_pretty_json_across_buffer_flushes() {
        let root = state();
        let parent = root.parent().unwrap();
        let path = parent.join("out.json");
        let value = serde_json::json!({
            "measurements": vec![("A\nB", 1.25); 1024],
            "complete": true,
        });
        Export::plan(&root, &path)
            .unwrap()
            .write_json(&value)
            .unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            serde_json::to_vec_pretty(&value).unwrap()
        );
        fs::remove_file(path).unwrap();
        assert!(uninstall(&root, true).unwrap());
        fs::remove_dir(parent).unwrap();
    }

    #[test]
    fn invalid_json_does_not_create_an_export() {
        let root = state();
        let parent = root.parent().unwrap();
        let path = parent.join("out.json");
        let invalid_keys = std::collections::BTreeMap::from([((1, 2), true)]);
        let export = Export::plan(&root, &path).unwrap();
        let error = export.write_json(&invalid_keys).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!path.exists());
        assert!(uninstall(&root, true).unwrap());
        fs::remove_dir(parent).unwrap();
    }

    #[test]
    fn readers_exclude_removal_and_only_one_operation_can_hold_the_marker() {
        let root = state();
        let reader = state_lock(&root, false).unwrap();
        assert!(state_lock(&root, false).is_ok());
        assert!(uninstall(&root, true).is_err());
        let operation = operation_lock(&root).unwrap();
        assert!(operation_lock(&root).is_err());
        assert_eq!(
            history_lock(&root).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(archive_lock(&root).is_err());
        drop(operation);
        let first = history_lock(&root).unwrap();
        let second = archive_lock(&root).unwrap().unwrap();
        assert!(operation_lock(&root).is_err());
        drop(first);
        assert!(operation_lock(&root).is_err());
        drop(second);
        assert!(operation_lock(&root).is_ok());
        drop(reader);
        assert!(!uninstall(&root, false).unwrap());
        assert!(root.join("agent.key").exists());
        assert!(uninstall(&root, true).unwrap());
        assert!(!root.exists());
        assert!(archive_lock(root.parent().unwrap()).unwrap().is_none());
        assert!(!root.parent().unwrap().join(config::STATE_MARKER).exists());
        fs::remove_dir(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn interrupted_runs_are_named_once_and_never_confused_with_live_or_finished_ones() {
        let root = state();
        assert_eq!(interrupted(&root).unwrap(), Some(Vec::new()));
        let ids: Vec<RunId> = (0..3).map(|_| RunId::try_new().unwrap()).collect();
        let scratch = root.join("scratch");
        let runs = root.join("runs");
        for dir in [&scratch, &runs] {
            config::create_private_directory(dir).unwrap();
        }
        // Killed while measuring, killed while committing, and finished with
        // a scratch directory that could not be removed.
        for id in &ids {
            config::create_private_directory(&scratch.join(id.as_str())).unwrap();
        }
        let partial = runs.join(format!(".{}.partial", ids[1]));
        config::create_private_directory(&partial).unwrap();
        config::create_private_directory(&runs.join(ids[2].as_str())).unwrap();
        config::create_private_directory(&scratch.join("not-a-run")).unwrap();

        let label = "com.getdarc.darcbench.run=0123456789abcdef0123456789abcdef";
        let marker = scratch.join(ids[0].as_str()).join(label);
        write_new(&marker, &[]).unwrap();
        let reader = history_lock(&root).unwrap();
        let found = interrupted(&root).unwrap().unwrap();
        drop(reader);
        let first = found.iter().find(|r| r.run_id == ids[0].as_str()).unwrap();
        assert_eq!(first.container_labels, [label]);
        fs::remove_file(marker).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        let stage = |id: &RunId| {
            found
                .iter()
                .find(|run| run.run_id == id.as_str())
                .map(|run| (run.stage, run.paths.len()))
        };
        assert_eq!(stage(&ids[0]), Some(("measuring", 1)));
        assert_eq!(stage(&ids[1]), Some(("committing", 2)));
        assert_eq!(stage(&ids[2]), None);

        // A live run in another process holds this lock and looks the same.
        let live = operation_lock(&root).unwrap();
        assert_eq!(interrupted(&root).unwrap(), None);
        drop(live);

        fs::remove_dir(runs.join(ids[2].as_str())).unwrap();
        let refusal = uninstall(&root, true).unwrap_err().to_string();
        assert!(refusal.contains("interrupted run"), "{refusal}");
        assert!(partial.exists());
        fs::remove_dir(partial).unwrap();
        fs::remove_dir(scratch.join("not-a-run")).unwrap();
        for id in &ids {
            fs::remove_dir(scratch.join(id.as_str())).unwrap();
        }
        assert!(uninstall(&root, true).unwrap());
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
