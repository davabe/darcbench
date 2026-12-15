//! Charge the actual filesystems used by persistent container workloads.
//! Preflight never starts the local engine. A second check after discovery
//! can see its store and any separately mounted image-copy directory.

use super::{ContainerError, Runtime};
use std::path::{Path, PathBuf};

const MIB: u64 = 1 << 20;

/// Planned simultaneous allocations. A shared mount needs the sum of
/// independent uses and one free-space reserve. Multiple paths into the
/// same store share the store allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StoragePlan {
    pub scratch: u64,
    pub store: u64,
    pub image_copy: u64,
}

pub(crate) const WORDPRESS: StoragePlan = StoragePlan {
    scratch: 0,
    store: 350 * MIB,
    image_copy: 0,
};

// The 18 MiB context coexists with its tar. Docker's snapshotter can hold
// compressed and unpacked copies. Podman can stage an extra copy in a
// third directory. See docs/experiments/2026-12-15-container-storage.md.
pub(crate) const DEPLOYMENT: StoragePlan = StoragePlan {
    scratch: 48 * MIB,
    store: 96 * MIB,
    image_copy: 32 * MIB,
};

impl StoragePlan {
    pub fn for_module(id: &str) -> Option<Self> {
        match id {
            crate::wordpress_site::MODULE_ID => Some(WORDPRESS),
            crate::deployment_container::MODULE_ID => Some(DEPLOYMENT),
            _ => None,
        }
    }

    pub const fn total(self) -> u64 {
        self.scratch + self.store + self.image_copy
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Scratch,
    Store,
    Copy,
}

#[derive(Debug)]
struct Site {
    path: PathBuf,
    role: Role,
    device: u64,
    available: u64,
}

impl Site {
    fn at(role: Role, path: &Path) -> Result<Self, ContainerError> {
        use rustix::fs::{fstat, fstatvfs, open, Mode, OFlags, StatVfsMountFlags};

        // Pin the directory while reading identity and free space. O_PATH
        // works on a daemon-owned root even without directory listing rights.
        let file = open(
            path,
            OFlags::CLOEXEC | OFlags::PATH | OFlags::NOFOLLOW | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(|_| ContainerError::StorageUnknown)?;
        let metadata = fstat(&file).map_err(|_| ContainerError::StorageUnknown)?;
        let stat = fstatvfs(&file).map_err(|_| ContainerError::StorageUnknown)?;
        if stat.f_flag.contains(StatVfsMountFlags::RDONLY) {
            return Err(ContainerError::StorageUnknown);
        }
        Ok(Self {
            path: path.to_owned(),
            role,
            device: metadata.st_dev,
            available: stat
                .f_bavail
                .checked_mul(stat.f_frsize)
                .ok_or(ContainerError::StorageUnknown)?,
        })
    }
}

fn check_sites(plan: StoragePlan, sites: &[Site]) -> Result<(), ContainerError> {
    if !sites.iter().any(|s| s.role == Role::Store)
        || (plan.scratch > 0 && !sites.iter().any(|s| s.role == Role::Scratch))
    {
        return Err(ContainerError::StorageUnknown);
    }
    for site in sites {
        let shares = |role| {
            sites
                .iter()
                .any(|s| s.device == site.device && s.role == role)
        };
        let required = [
            (Role::Scratch, plan.scratch),
            (Role::Store, plan.store),
            (Role::Copy, plan.image_copy),
        ]
        .into_iter()
        .filter(|(role, _)| shares(*role))
        .map(|(_, bytes)| bytes)
        .sum::<u64>();
        if site.available < required + crate::MIN_FREE_BYTES {
            return Err(ContainerError::StorageSpace {
                required_mib: required.div_ceil(MIB),
                available_mib: site.available / MIB,
            });
        }
    }
    Ok(())
}

/// Untimed admission for the next deployment operation. The context has
/// already been written. Only export can still add a tar file to scratch.
#[derive(Clone, Copy)]
pub(crate) enum NextWrite {
    Build,
    Export,
    Import,
    Startup,
}

pub(crate) struct StorageGuard(Vec<Site>);

impl StorageGuard {
    pub(crate) fn recheck(&self, next: NextWrite) -> Result<(), ContainerError> {
        let mut live = Vec::with_capacity(self.0.len());
        for original in &self.0 {
            let current = Site::at(original.role, &original.path)?;
            if current.device != original.device {
                return Err(ContainerError::StorageUnknown);
            }
            live.push(current);
        }
        // Recheck the entire layer allowance before each image operation.
        // An image removal need not release the underlying cached layers.
        let mut plan = DEPLOYMENT;
        if matches!(next, NextWrite::Startup) {
            plan.store = 0;
        }
        if matches!(next, NextWrite::Build | NextWrite::Startup) {
            plan.image_copy = 0;
        }
        plan.scratch = if matches!(next, NextWrite::Export) {
            plan.scratch / 2
        } else {
            0
        };
        check_sites(plan, &live)
    }
}

/// These paths remain private to the process. The format retrieves no
/// registry names, credentials, daemon labels or proxy settings.
const PODMAN_STORE: &str =
    "[{{json .Store.GraphRoot}},{{json .Store.VolumePath}},{{json .Store.ImageCopyTmpDir}},{{json .Store.GraphDriverName}}]";
const DOCKER_STORE: &str = "[{{json .DockerRootDir}},{{json .Driver}},{{json .DriverStatus}}]";

fn local_path(path: &Path) -> Result<&Path, ContainerError> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(ContainerError::StorageUnknown);
    }
    Ok(path)
}

fn podman_sites(info: &str, plan: StoragePlan) -> Result<Vec<Site>, ContainerError> {
    let (root, volumes, temp, driver): (PathBuf, PathBuf, PathBuf, String) =
        serde_json::from_str(info).map_err(|_| ContainerError::StorageUnknown)?;
    // Copying full parent layers (e.g. vfs) has a different footprint.
    if driver != "overlay" {
        return Err(ContainerError::StorageUnknown);
    }
    let mut sites = vec![Site::at(Role::Store, local_path(&root)?)?];
    if plan == WORDPRESS {
        // Podman can create the volume directory lazily.
        let existing = darcbench_inventory::storage::StorageInfo::existing_directory_or_ancestor(
            local_path(&volumes)?,
        )
        .ok_or(ContainerError::StorageUnknown)?;
        sites.push(Site::at(Role::Store, existing)?);
    } else {
        sites.push(Site::at(Role::Copy, local_path(&temp)?)?);
    }
    Ok(sites)
}

/// Individual overlay mounts and existing named volumes do not receive
/// this run's new data. A separate mount at their parent still matters.
#[derive(Clone, Copy)]
enum CheckMounts {
    Parent,
    Descendants,
    Tree,
}

fn mount_clear(mut reader: impl std::io::BufRead, path: &Path, scope: CheckMounts) -> bool {
    use std::os::unix::ffi::OsStrExt;
    // mountinfo field five uses octal escapes. Match whole components
    // without decoding someone else's (possibly non-UTF-8) mount names.
    let mut wanted = Vec::new();
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b' ' => wanted.extend_from_slice(br"\040"),
            b'\t' => wanted.extend_from_slice(br"\011"),
            b'\n' => wanted.extend_from_slice(br"\012"),
            b'\\' => wanted.extend_from_slice(br"\134"),
            _ => wanted.push(byte),
        }
    }
    let mut saw_root = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return saw_root,
            Err(_) => return false,
            Ok(_) => {}
        }
        let Some(mount) = line.split(|&b| b == b' ').nth(4) else {
            return false;
        };
        saw_root |= mount == b"/";
        let at_path = mount == wanted;
        let below_path = mount
            .strip_prefix(wanted.as_slice())
            .is_some_and(|s| s.starts_with(b"/"));
        if match scope {
            CheckMounts::Parent => at_path,
            CheckMounts::Descendants => below_path,
            CheckMounts::Tree => at_path || below_path,
        } {
            return false;
        }
    }
}

fn require_clear(path: &Path, scope: CheckMounts) -> Result<(), ContainerError> {
    let table =
        std::fs::File::open("/proc/self/mountinfo").map_err(|_| ContainerError::StorageUnknown)?;
    if !mount_clear(std::io::BufReader::new(table), path, scope) {
        return Err(ContainerError::StorageUnknown);
    }
    Ok(())
}

/// Docker normally prevents an unprivileged client from looking inside
/// its data root. Only charge an inaccessible child to the root if the
/// local mount table rules out a separate destination for this workload.
fn docker_child(root: &Path, name: &str) -> Result<Site, ContainerError> {
    let child = root.join(name);
    let tree = matches!(name, "containerd" | "buildkit");
    match child.symlink_metadata() {
        Ok(_) => {
            if tree {
                require_clear(&child, CheckMounts::Descendants)?;
            }
            Site::at(Role::Store, &child)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Site::at(Role::Store, root),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            require_clear(
                &child,
                if tree {
                    CheckMounts::Tree
                } else {
                    CheckMounts::Parent
                },
            )?;
            Site::at(Role::Store, root)
        }
        Err(_) => Err(ContainerError::StorageUnknown),
    }
}
fn docker_sites(
    info: &str,
    plan: StoragePlan,
    containerd_address: impl FnOnce() -> Result<String, ContainerError>,
) -> Result<Vec<Site>, ContainerError> {
    type EngineInfo = (PathBuf, String, Option<Vec<[String; 2]>>);
    let (root, driver, status): EngineInfo =
        serde_json::from_str(info).map_err(|_| ContainerError::StorageUnknown)?;
    let root = local_path(&root)?
        .canonicalize()
        .map_err(|_| ContainerError::StorageUnknown)?;
    let mut sites = vec![Site::at(Role::Store, &root)?];
    let snapshotter = status
        .iter()
        .flatten()
        .any(|[key, value]| key == "driver-type" && value == "io.containerd.snapshotter.v1");
    let image = if snapshotter && driver == "overlayfs" {
        // The API supplies a socket address. A custom root behind the
        // default system socket is not discoverable via Docker info.
        match containerd_address()?.trim() {
            "/var/run/docker/containerd/containerd.sock"
            | "/run/docker/containerd/containerd.sock" => docker_child(&root, "containerd")?,
            "/run/containerd/containerd.sock" | "/var/run/containerd/containerd.sock" => {
                let system = Path::new("/var/lib/containerd");
                require_clear(system, CheckMounts::Descendants)?;
                Site::at(Role::Store, system)?
            }
            _ => return Err(ContainerError::StorageUnknown),
        }
    } else if !snapshotter && matches!(driver.as_str(), "overlay2" | "fuse-overlayfs") {
        docker_child(&root, &driver)?
    } else {
        return Err(ContainerError::StorageUnknown);
    };
    sites.push(image);
    if plan == WORDPRESS {
        sites.push(docker_child(&root, "volumes")?);
    } else {
        sites.push(docker_child(&root, "buildkit")?);
        sites.push(docker_child(&root, "tmp")?);
    }
    Ok(sites)
}

impl Runtime<'_> {
    fn storage_info(&self, template: &str) -> Result<String, ContainerError> {
        let output = self.control(&["info", "--format", template])?;
        if !output.succeeded() {
            return Err(ContainerError::StorageUnknown);
        }
        Ok(output.stdout)
    }

    pub(crate) fn check_storage(
        &self,
        plan: StoragePlan,
        scratch: Option<&Path>,
    ) -> Result<StorageGuard, ContainerError> {
        let mut sites = if self.podman() {
            podman_sites(&self.storage_info(PODMAN_STORE)?, plan)?
        } else {
            docker_sites(&self.storage_info(DOCKER_STORE)?, plan, || {
                self.storage_info("{{.Containerd.Address}}")
            })?
        };
        if plan.scratch > 0 {
            let scratch = scratch.ok_or(ContainerError::StorageUnknown)?;
            sites.push(Site::at(Role::Scratch, local_path(scratch)?)?);
        }
        check_sites(plan, &sites)?;
        Ok(StorageGuard(sites))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(role: Role, device: u64, spare_mib: u64) -> Site {
        Site {
            path: PathBuf::new(),
            role,
            device,
            available: crate::MIN_FREE_BYTES + spare_mib * MIB,
        }
    }

    #[test]
    fn concurrent_uses_share_space_but_aliases_do_not_double_charge_it() {
        use Role::{Copy, Scratch, Store};
        let mut separate = [site(Store, 1, 96), site(Scratch, 2, 48), site(Copy, 3, 32)];
        assert!(check_sites(DEPLOYMENT, &separate).is_ok());
        for i in 0..3 {
            separate[i].available -= 1;
            assert!(matches!(
                check_sites(DEPLOYMENT, &separate),
                Err(ContainerError::StorageSpace { .. })
            ));
            separate[i].available += 1;
        }
        let mut shared = [
            site(Store, 1, 176),
            site(Scratch, 1, 176),
            site(Copy, 1, 176),
            site(Store, 1, 176),
        ];
        assert!(check_sites(DEPLOYMENT, &shared).is_ok());
        shared[3].available -= 1;
        assert!(matches!(
            check_sites(DEPLOYMENT, &shared),
            Err(ContainerError::StorageSpace {
                required_mib: 176,
                ..
            })
        ));
        assert!(check_sites(DEPLOYMENT, &[site(Store, 1, 999)]).is_err());
        assert!(check_sites(DEPLOYMENT, &[site(Scratch, 1, 999)]).is_err());
        assert!(check_sites(WORDPRESS, &[]).is_err());
        assert!(check_sites(WORDPRESS, &[site(Store, 1, 350)]).is_ok());
        assert!(check_sites(WORDPRESS, &[site(Store, 1, 350), site(Store, 2, 349)]).is_err());
    }

    #[test]
    fn a_protected_nested_mount_never_inherits_a_sibling_budget() {
        let root = b"26 25 8:1 / / rw - ext4 /dev/test rw\n";
        let path = Path::new("/data one/docker/volumes");
        assert!(mount_clear(&root[..], path, CheckMounts::Tree));
        for (submount, ok) in [
            ("volumes", false),
            ("volumes/subdir", false),
            ("volumes2", true),
        ] {
            let mut line = root.to_vec();
            line.extend_from_slice(
                format!("27 26 8:2 / /data\\040one/docker/{submount} rw - tmpfs tmpfs rw\n")
                    .as_bytes(),
            );
            assert_eq!(mount_clear(line.as_slice(), path, CheckMounts::Tree), ok);
        }
        assert!(!mount_clear(&b""[..], path, CheckMounts::Tree));
        assert!(!mount_clear(&b"truncated\n"[..], path, CheckMounts::Tree));
    }

    #[test]
    #[allow(clippy::expect_used)] // A missing fixture is a test failure.
    fn a_disappearing_or_replaced_store_blocks_the_next_write() {
        let session = super::super::Session::create().expect("private test directory");
        let mut current = Site::at(Role::Store, &session.home).expect("readable store");
        current.device ^= 1;
        let moved = StorageGuard(vec![current]);
        assert!(matches!(
            moved.recheck(NextWrite::Build),
            Err(ContainerError::StorageUnknown)
        ));
        let stale = StorageGuard(vec![Site::at(Role::Store, &session.home).expect("store")]);
        drop(session);
        for operation in [
            NextWrite::Build,
            NextWrite::Export,
            NextWrite::Import,
            NextWrite::Startup,
        ] {
            assert!(matches!(
                stale.recheck(operation),
                Err(ContainerError::StorageUnknown)
            ));
        }
    }

    #[test]
    fn existing_container_views_are_distinct_from_future_data_locations() {
        let table = b"26 25 8:1 / / rw - ext4 /dev/test rw\n27 26 8:2 / /store/overlay2/old/merged rw - overlay overlay rw\n";
        let root = Path::new("/store/overlay2");
        assert!(mount_clear(&table[..], root, CheckMounts::Parent));
        assert!(!mount_clear(&table[..], root, CheckMounts::Descendants));
        let exact = b"26 25 8:1 / / rw - ext4 /dev/test rw\n27 26 8:2 / /store/overlay2 rw - tmpfs tmpfs rw\n";
        assert!(!mount_clear(&exact[..], root, CheckMounts::Parent));
        assert!(mount_clear(&exact[..], root, CheckMounts::Descendants));
    }

    #[test]
    #[allow(clippy::expect_used)] // A missing fixture is a test failure.
    fn storage_locations_must_be_local_directories() {
        let session = super::super::Session::create().expect("a private test directory");
        let dir = &session.home;
        let base = serde_json::json!([dir, "overlay2", null]).to_string();
        let snapshot = serde_json::json!([
            dir,
            "overlayfs",
            [["driver-type", "io.containerd.snapshotter.v1"]]
        ])
        .to_string();
        let never = || Err(ContainerError::StorageUnknown);
        assert!(docker_sites(&base, DEPLOYMENT, never).is_ok());
        assert!(docker_sites(&snapshot, DEPLOYMENT, || Ok(
            "/run/docker/containerd/containerd.sock".into()
        ))
        .is_ok());
        assert!(docker_sites(&snapshot, DEPLOYMENT, || Ok("/custom/socket".into())).is_err());
        assert!(docker_sites(&snapshot, WORDPRESS, never).is_err());
        assert!(docker_sites(&base, WORDPRESS, never).is_ok());
        let copying = serde_json::json!([dir, "vfs", null]).to_string();
        assert!(docker_sites(&copying, WORDPRESS, never).is_err());
        assert!(docker_sites(r#"[".","overlay2",null]"#, DEPLOYMENT, never).is_err());
        assert!(docker_sites(r#"["/tmp","unrecognised",null]"#, DEPLOYMENT, never).is_err());
        assert!(docker_sites("{}", WORDPRESS, never).is_err());
        let podman =
            serde_json::json!([dir, dir.join("not-created-yet"), dir, "overlay"]).to_string();
        assert!(podman_sites(&podman, WORDPRESS).is_ok());
        assert!(podman_sites(&podman.replace("\"overlay\"", "\"vfs\""), WORDPRESS).is_err());
        assert!(podman_sites(&podman, DEPLOYMENT).is_ok());
        assert!(podman_sites(r#"["/tmp","/tmp","/dev/null","overlay"]"#, DEPLOYMENT).is_err());
        assert!(podman_sites(r#"["/tmp","/tmp/../tmp","/tmp","overlay"]"#, WORDPRESS).is_err());
        assert!(podman_sites(r#"["/tmp","/tmp"]"#, DEPLOYMENT).is_err());
    }
}
