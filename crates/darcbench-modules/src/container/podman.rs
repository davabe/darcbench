//! Rootless Podman stores images under XDG_DATA_HOME by default. Changing
//! HOME alone selects a new, empty image store on every module invocation.
//! Keep the user-owned store while isolating client configuration and auth.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

pub(super) type Paths = Vec<(&'static str, OsString)>;

pub(super) fn paths() -> Result<Paths, &'static str> {
    // Rootless helpers such as newuidmap must be located on a known path.
    let mut paths = vec![("PATH", OsString::from("/usr/bin:/usr/sbin:/bin:/sbin"))];
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        return Ok(paths);
    }
    let variable = |name| std::env::var_os(name).filter(|s| !s.is_empty());
    paths.extend(rootless(
        uid,
        variable("XDG_DATA_HOME"),
        variable("HOME"),
        variable("XDG_RUNTIME_DIR"),
    )?);
    Ok(paths)
}

fn rootless(
    uid: u32,
    data: Option<OsString>,
    home: Option<OsString>,
    runtime: Option<OsString>,
) -> Result<Paths, &'static str> {
    let mut paths = Vec::new();
    let data = data
        .map(PathBuf::from)
        .or_else(|| home.map(|p| PathBuf::from(p).join(".local/share")))
        .ok_or("rootless Podman needs XDG_DATA_HOME or HOME")?;
    if !trusted(&data.join("containers/storage"), uid, false) {
        return Err("preload images in an existing, trusted rootless Podman store under XDG_DATA_HOME or ~/.local/share");
    }
    paths.push(("XDG_DATA_HOME", data.into_os_string()));
    if let Some(dir) = runtime.map(PathBuf::from) {
        if !trusted(&dir, uid, true) {
            return Err("rootless Podman needs a private user-owned XDG_RUNTIME_DIR");
        }
        paths.push(("XDG_RUNTIME_DIR", dir.into_os_string()));
    }
    Ok(paths)
}

fn trusted(path: &Path, uid: u32, private: bool) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    path.ancestors().all(|dir| {
        let Ok(m) = std::fs::symlink_metadata(dir) else {
            return false;
        };
        let parent = dir != path;
        let system = parent && m.uid() == 0;
        let sticky = system && m.mode() & 0o1000 != 0;
        let mask = if private && !parent { 0o077 } else { 0o022 };
        m.is_dir() && (system || m.uid() == uid) && (sticky || m.mode() & mask == 0)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::container::Session;
    use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};

    fn directory(path: &Path) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .unwrap();
    }

    #[test]
    fn retain_the_preloaded_store_and_private_runtime_directory_only() {
        let dir = Session::create().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let home = &dir.home;
        let data = home.join(".local/share");
        let runtime = home.join("runtime");
        let resolve = |data, runtime| rootless(uid, data, Some(home.clone().into()), runtime);
        assert!(resolve(None, None).is_err());
        directory(&data.join("containers/storage"));
        directory(&runtime);
        let paths = resolve(None, Some(runtime.clone().into())).unwrap();
        assert_eq!(
            paths,
            [
                ("XDG_DATA_HOME", data.clone().into_os_string()),
                ("XDG_RUNTIME_DIR", runtime.clone().into_os_string())
            ]
        );
        let custom = home.join("custom");
        directory(&custom.join("containers/storage"));
        assert_eq!(
            resolve(Some(custom.clone().into()), None).unwrap(),
            [("XDG_DATA_HOME", custom.into_os_string())]
        );
        assert!(resolve(Some("relative".into()), None).is_err());
        assert!(resolve(Some(data.join("../share").into()), None).is_err());
        let alias = home.join("alias");
        symlink(&data, &alias).unwrap();
        assert!(resolve(Some(alias.into()), None).is_err());
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(resolve(None, Some(runtime.into())).is_err());
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(resolve(None, None).is_err());
    }
}
