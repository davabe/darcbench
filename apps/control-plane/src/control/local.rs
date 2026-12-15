//! Private paths shared by the API, credential recovery and queue workers.
use anyhow::{ensure, Context};
use rustix::process::geteuid;
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Component, Path, PathBuf},
};

pub(super) enum Access {
    Search,
    Bind,
    Persist,
}

pub(super) fn private_dir(path: &Path, access: Access) -> anyhow::Result<()> {
    let required = match access {
        Access::Search => 0o100,  // Workers open known names.
        Access::Bind => 0o300,    // Create and remove the socket.
        Access::Persist => 0o700, // Also open the directory for fsync.
    };
    ensure!(path.is_absolute(), "use an absolute private directory");
    let uid = geteuid().as_raw();
    let mut current = PathBuf::new();
    for part in path.components() {
        ensure!(
            matches!(part, Component::RootDir | Component::Normal(_)),
            "use a direct path to the private directory"
        );
        current.push(part);
        let meta = current.symlink_metadata()?;
        ensure!(
            meta.is_dir(),
            "directory path contains a link or non-directory"
        );
        if current == path {
            ensure!(
                meta.uid() == uid && meta.mode() & 0o077 == 0 && meta.mode() & required == required,
                "use a private directory owned by the current user (mode 0700)"
            );
        } else {
            // A root-owned sticky parent such as /tmp protects each user's
            // entries. Every subsequent component must pass its own check.
            let root = meta.uid() == 0;
            let sticky = root && meta.mode() & 0o1000 != 0;
            ensure!(
                (root || meta.uid() == uid) && (meta.mode() & 0o022 == 0 || sticky),
                "untrusted parent of private directory"
            );
        }
    }
    Ok(())
}

pub(super) fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    let meta = path.symlink_metadata()?;
    if !meta.file_type().is_socket() || meta.uid() != geteuid().as_raw() {
        return Err(io::Error::other("expected an owned Unix socket"));
    }
    Ok((meta.dev(), meta.ino()))
}

pub(super) fn remove_socket(path: &Path, identity: (u64, u64)) -> anyhow::Result<()> {
    private_dir(
        path.parent().context("missing socket directory")?,
        Access::Bind,
    )?;
    match socket_identity(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        current => ensure!(current? == identity, "refusing to remove a replaced socket"),
    }
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(test)]
pub(super) struct TestDir(pub(super) PathBuf);

#[cfg(test)]
impl TestDir {
    pub(super) fn new() -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path = Path::new("/tmp").join(format!("darc-control-{}", super::access::secret()?));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)] // Assertions test the contract, ? propagates fixture failures.
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn each_operation_requires_only_the_access_it_uses() -> anyhow::Result<()> {
        let root = TestDir::new()?;
        let dir = root.0.join("private");
        fs::create_dir(&dir)?;
        for (mode, search, bind, persist) in [
            (0o700, true, true, true),
            (0o500, true, false, false),
            (0o300, true, true, false),
            (0o100, true, false, false),
            (0o600, false, false, false),
            (0o750, false, false, false),
        ] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode))?;
            assert_eq!(private_dir(&dir, Access::Search).is_ok(), search);
            assert_eq!(private_dir(&dir, Access::Bind).is_ok(), bind);
            assert_eq!(private_dir(&dir, Access::Persist).is_ok(), persist);
        }
        Ok(())
    }

    #[test]
    fn reject_replaceable_ancestors_and_indirect_paths() -> anyhow::Result<()> {
        let root = TestDir::new()?;
        let parent = root.0.join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&child, fs::Permissions::from_mode(0o700))?;
        private_dir(&child, Access::Persist)?;
        let link = root.0.join("link");
        symlink(&parent, &link)?;
        for path in [
            link.join("child"),
            link.join("."),
            child.join("../child"),
            "relative".into(),
        ] {
            assert!(private_dir(&path, Access::Search).is_err());
        }
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777))?;
        assert!(private_dir(&child, Access::Search).is_err());
        Ok(())
    }

    #[test]
    fn cleanup_never_unlinks_a_file_or_symlink() -> anyhow::Result<()> {
        let root = TestDir::new()?;
        let path = root.0.join("service");
        let target = root.0.join("target");
        remove_socket(&path, (1, 1))?;
        fs::write(&path, b"keep")?;
        let meta = path.metadata()?;
        let id = (meta.dev(), meta.ino());
        assert!(remove_socket(&path, id).is_err());
        fs::rename(&path, &target)?;
        symlink(&target, &path)?;
        assert!(remove_socket(&path, id).is_err());
        assert_eq!(fs::read(path)?, b"keep");
        Ok(())
    }
}
