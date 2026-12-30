//! Block devices, filesystems and the storage context a result depends on.
//!
//! Two identical NVMe drives produce very different fio numbers depending on
//! filesystem, mount options, RAID layer and whether the volume is
//! network-attached. Capturing that context is what makes a storage score
//! comparable at all.

use std::borrow::Cow;
use std::path::Path;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};

use crate::redact::{legacy_mounts, REDACTED};
use crate::{read_file, read_parse, Gap};

mod md;
pub mod target;
pub use md::{MdMonitor, MdRaid};

/// A transient admission check. These counters are intentionally absent
/// from the environment digest and the stored inventory.
#[derive(Clone, Copy, Debug, Default)]
pub struct WriteCapacity {
    pub bytes: Option<u64>,
    /// Some filesystems report no fixed limit. A zero total on those
    /// filesystems does not mean that the next file cannot be created.
    pub inodes: Option<u64>,
}

impl WriteCapacity {
    pub fn at(path: &Path) -> Option<Self> {
        let stat = rustix::fs::statvfs(path).ok()?;
        Some(Self::from_counts(
            stat.f_bavail,
            stat.f_frsize,
            stat.f_files,
            stat.f_favail,
        ))
    }

    fn from_counts(blocks: u64, size: u64, files: u64, free: u64) -> Self {
        Self {
            bytes: blocks.checked_mul(size),
            inodes: (files > 0).then_some(free),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageInfo {
    pub devices: Vec<BlockDevice>,
    pub mounts: Vec<Mount>,
    /// True when any software RAID, LVM, ZFS or network-storage indicator was
    /// found. Such a stack must be disclosed alongside any storage score.
    pub complex_stack: bool,
    pub stack_indicators: Vec<String>,
    /// Current activity on visible Linux MD arrays. Absent on older
    /// inventories and when this machine exposes no MD arrays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md_raid: Option<MdRaid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockDevice {
    pub name: String,
    pub model: Option<String>,
    pub size_bytes: u64,
    /// `false` for SSD/NVMe, `true` for spinning media.
    pub rotational: Option<bool>,
    /// `nvme`, `sata`/`scsi`, `virtio`, `mmc`, `md`, `dm`, or `unknown`.
    pub transport: String,
    pub scheduler: Option<String>,
    pub queue_depth: Option<u32>,
    pub physical_block_size: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct Mount {
    /// Retained for historical verification only. New inventories discard
    /// the source, which can be a server, user, volume name or export path.
    pub source: String,
    pub target: String,
    pub fstype: String,
    pub options: Vec<String>,
    /// True for filesystems whose performance is not the local disk's:
    /// nfs, cifs, ceph, glusterfs, a hypervisor's virtiofs share and friends.
    pub network_backed: bool,
}

// Mount options form an open-ended, filesystem-specific language. Even a
// bare word can be part of a credential or a path split at a comma. Keep
// only complete, known flags. Never copy arbitrary key/value pairs.
// Versioned because storage.mixed 3.1.2 serializes these flags into
// comparison records. Expanding ordinary inventory must not change them.
const PUBLIC_OPTIONS: &[&str] = PUBLIC_OPTIONS_V1;
const PUBLIC_OPTIONS_V1: &[&str] = &[
    "ro",
    "rw",
    "sync",
    "async",
    "dirsync",
    "atime",
    "relatime",
    "noatime",
    "nodiratime",
    "strictatime",
    "lazytime",
    "discard",
    "nodiscard",
    "discard=async",
    "data=ordered",
    "data=journal",
    "data=writeback",
    "barrier",
    "nobarrier",
    "dax",
    "inode64",
    "nosuid",
    "nodev",
    "noexec",
    "nosymfollow",
    "noswap",
    "usrquota",
    "grpquota",
    "prjquota",
    "hard",
    "soft",
    "tcp",
    "udp",
];

fn public_fstype(kind: &str) -> &str {
    // A FUSE subtype can itself be chosen by a user-space program.
    if NETWORK_FILESYSTEMS.contains(&kind)
        || matches!(
            kind,
            "ext2"
                | "ext3"
                | "ext4"
                | "xfs"
                | "btrfs"
                | "zfs"
                | "overlay"
                | "tmpfs"
                | "squashfs"
                | "vfat"
                | "exfat"
                | "ntfs"
                | "ntfs3"
                | "f2fs"
                | "erofs"
                | "iso9660"
                | "fuse"
                | "fuseblk"
                | "bcachefs"
                | "jfs"
                | "reiserfs"
        )
    {
        kind
    } else {
        REDACTED
    }
}

fn public_target(target: &str) -> &str {
    // The root mount supplies the performance digest. Keep only fixed,
    // system-wide mount points, never a path prefix with a private suffix.
    match target {
        "/" | "/tmp" | "/var" | "/var/tmp" | "/run" | "/dev/shm" | "/boot" | "/boot/efi" => target,
        _ => REDACTED,
    }
}

impl Mount {
    pub(crate) fn is_private(&self) -> bool {
        self.source != REDACTED
            || self.target != public_target(&self.target)
            || self.fstype != public_fstype(&self.fstype)
            || self
                .options
                .iter()
                .any(|o| !PUBLIC_OPTIONS.contains(&o.as_str()))
    }

    pub(crate) fn redact(&mut self) {
        if self.is_private() {
            self.source = REDACTED.into();
            self.target = public_target(&self.target).into();
            self.fstype = public_fstype(&self.fstype).into();
            self.options
                .retain(|o| PUBLIC_OPTIONS.contains(&o.as_str()));
        }
    }
}

impl std::fmt::Debug for Mount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mount")
            .field("fstype", &public_fstype(&self.fstype))
            .field("network_backed", &self.network_backed)
            .finish_non_exhaustive()
    }
}

impl Serialize for Mount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Do not trust a manually constructed or deserialized inventory.
        // Even --include-sensitive cannot expose arbitrary mount options.
        let mut sanitized;
        let mount = if !legacy_mounts() && self.is_private() {
            sanitized = self.clone();
            sanitized.redact();
            &sanitized
        } else {
            self
        };
        let mut fields = serializer.serialize_struct("Mount", 5)?;
        fields.serialize_field("source", &mount.source)?;
        fields.serialize_field("target", &mount.target)?;
        fields.serialize_field("fstype", &mount.fstype)?;
        fields.serialize_field("options", &mount.options)?;
        fields.serialize_field("network_backed", &mount.network_backed)?;
        fields.end()
    }
}

const NETWORK_FILESYSTEMS: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "ceph",
    "glusterfs",
    "lustre",
    "9p",
    "virtiofs",
    "sshfs",
    // Clients that run in user space. The mount table prefixes their type.
    "fuse.sshfs",
    "fuse.glusterfs",
    "fuse.ceph-fuse",
];

/// Pseudo-filesystems that carry no storage-performance meaning.
const PSEUDO_FILESYSTEMS: &[&str] = &[
    "proc",
    "sysfs",
    "devpts",
    "devtmpfs",
    "cgroup",
    "cgroup2",
    "securityfs",
    "pstore",
    "bpf",
    "tracefs",
    "debugfs",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "binfmt_misc",
    "autofs",
    "nsfs",
    "ramfs",
    "efivarfs",
    "selinuxfs",
];

/// Linux UAPI magic.h. Use the statfs type from the file descriptor for
/// enforcement even if the mount table is absent, stale or ambiguous.
pub fn memory_filesystem(magic: u32) -> Option<&'static str> {
    match magic {
        0x0102_1994 => Some("tmpfs"),
        0x8584_58f6 => Some("ramfs"),
        0x9584_58f6 => Some("hugetlbfs"),
        _ => None,
    }
}

impl StorageInfo {
    pub fn collect(gaps: &mut Vec<Gap>) -> Self {
        let devices = collect_devices(Path::new("/sys/block"));
        if devices.is_empty() {
            gaps.push(Gap {
                field: "storage.devices".into(),
                reason: "/sys/block empty or unreadable (common inside containers)".into(),
            });
        }
        let mounts = collect_mounts(Path::new(MOUNT_TABLE), gaps);

        let mut indicators = Vec::new();
        let md_raid = md::collect(
            Path::new("/sys/block"),
            &devices,
            read_file("/proc/mdstat").as_deref(),
        );
        if let Some(md) = md_raid {
            indicators.push("software RAID (mdraid) active".into());
            if md.unknown > 0 {
                gaps.push(Gap {
                    field: "storage.md_raid".into(),
                    reason: "Incomplete Linux MD activity or redundancy information".into(),
                });
            }
        }
        if devices.iter().any(|d| d.transport == "dm") {
            indicators.push("device-mapper / LVM present".into());
        }
        if mounts.iter().any(|m| m.fstype == "zfs") {
            indicators.push("ZFS filesystem present".into());
        }
        if mounts.iter().any(|m| m.fstype == "btrfs") {
            indicators.push("Btrfs filesystem present".into());
        }
        if mounts.iter().any(|m| m.network_backed) {
            indicators.push("network-attached filesystem present".into());
        }
        if devices.iter().any(|d| d.transport == "virtio") {
            indicators.push("virtio block device (virtualised storage path)".into());
        }

        Self {
            complex_stack: !indicators.is_empty(),
            stack_indicators: indicators,
            md_raid,
            devices,
            mounts,
        }
    }

    /// Bytes available to an unprivileged writer on the filesystem containing
    /// `path`.
    ///
    /// Used by the storage safety guard, which refuses to start a write test
    /// that could fill a production disk. Uses `f_bavail` (space available to
    /// non-root) rather than `f_bfree`, so a run started as root cannot eat
    /// into the reserved-blocks margin that keeps a full filesystem
    /// recoverable.
    ///
    /// `None` means "could not determine", which callers MUST treat as unsafe
    /// rather than as unlimited.
    pub fn available_bytes_for(path: &std::path::Path) -> Option<u64> {
        WriteCapacity::at(path)?.bytes
    }

    /// Free space for `path`, falling back to its nearest existing ancestor.
    ///
    /// `statvfs` needs a path that exists, and the directory a run is about to
    /// write into frequently does not yet - the state directory is created on
    /// first use. Reporting `None` there is not merely unhelpful: every caller
    /// correctly treats unknown free space as unsafe, so a first run on a fresh
    /// install would be refused for want of a directory it was about to create.
    /// Only a missing component permits the fallback. Permission errors,
    /// dangling links and failed queries on an existing mount are inconclusive.
    pub fn available_bytes_for_or_ancestor(path: &std::path::Path) -> Option<u64> {
        Self::available_bytes_for(Self::existing_directory_or_ancestor(path)?)
    }

    /// A tmpfs limit is independent of the cgroup's available memory.
    /// Check the destination itself, including a separately mounted runs/
    /// or scratch/ directory. Unknown backing must be budgeted as resident.
    pub fn memory_backed_for_or_ancestor(path: &std::path::Path) -> Option<bool> {
        let stat = rustix::fs::statfs(Self::existing_directory_or_ancestor(path)?).ok()?;
        Some(memory_filesystem(stat.f_type as u32).is_some())
    }

    /// Find the existing directory where the next path component would be created.
    pub fn existing_directory_or_ancestor(path: &std::path::Path) -> Option<&std::path::Path> {
        let mut candidate = Some(path);
        while let Some(current) = candidate {
            match current.symlink_metadata() {
                Ok(meta) => return meta.is_dir().then_some(current),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    candidate = current.parent();
                }
                Err(_) => return None,
            }
        }
        None
    }

    /// Finds the mount point that actually backs `path`, so a report can say
    /// *which* filesystem a storage number describes.
    pub fn mount_for(&self, path: &std::path::Path) -> Option<&Mount> {
        let target = path.canonicalize().ok()?;
        if self.mounts.iter().any(|m| m.target == REDACTED) {
            // Resolve privately against the local mount table on demand. Do
            // not retain paths in the snapshot or guess after a topology change.
            let raw = std::fs::read(MOUNT_TABLE).ok()?;
            let table = String::from_utf8_lossy(&raw);
            if matches!(table, Cow::Owned(_)) {
                // A replaced byte can hide the mount of a path with such a
                // name. Report no mount for it, not one of its parents.
                target.to_str()?;
            }
            return self.lookup_local_mount(&target, &table);
        }
        self.mounts
            .iter()
            .filter(|m| target.starts_with(&m.target))
            .max_by_key(|m| m.target.len())
    }

    fn lookup_local_mount(&self, path: &std::path::Path, raw: &str) -> Option<&Mount> {
        let mut snapshot = self.mounts.iter();
        let mut best = None;
        let mut longest = 0;
        for (target, current) in parse_mounts(raw) {
            let recorded = snapshot.next()?;
            if recorded != &current {
                return None;
            }
            let target = target.replace("\\040", " ");
            if target.len() > longest && path.starts_with(&target) {
                longest = target.len();
                best = Some(recorded);
            }
        }
        if snapshot.next().is_some() {
            return None;
        }
        best
    }
}

/// NVMe multipath registers one hidden disk for each path to a namespace. Only
/// the shared disk can be opened, so a path is not a device of its own.
pub(crate) fn is_hidden(disk: &Path) -> bool {
    std::fs::read_to_string(disk.join("hidden")).is_ok_and(|value| value.trim() == "1")
}

fn collect_devices(root: &Path) -> Vec<BlockDevice> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut devices: Vec<BlockDevice> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            // Skip loop, ram and zram devices: they are not the machine's storage.
            if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
                return None;
            }
            if is_hidden(&entry.path()) {
                return None;
            }
            let base = entry.path().to_string_lossy().into_owned();
            // sysfs reports size in 512-byte sectors regardless of the device's
            // real block size.
            let sectors: u64 = read_parse(&format!("{base}/size")).unwrap_or(0);

            Some(BlockDevice {
                model: read_file(&format!("{base}/device/model"))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                size_bytes: sectors.saturating_mul(512),
                rotational: read_parse::<u8>(&format!("{base}/queue/rotational")).map(|v| v == 1),
                transport: classify_transport(&name, &base),
                scheduler: read_file(&format!("{base}/queue/scheduler"))
                    .and_then(|s| active_scheduler(s.trim())),
                queue_depth: read_parse(&format!("{base}/queue/nr_requests")),
                physical_block_size: read_parse(&format!("{base}/queue/physical_block_size")),
                name,
            })
        })
        .collect();
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    devices
}

fn classify_transport(name: &str, base: &str) -> String {
    if name.starts_with("nvme") {
        return "nvme".into();
    }
    if name.starts_with("vd") {
        return "virtio".into();
    }
    if name.starts_with("md") {
        return "md".into();
    }
    if name.starts_with("dm-") {
        return "dm".into();
    }
    if name.starts_with("mmcblk") {
        return "mmc".into();
    }
    if std::path::Path::new(&format!("{base}/device/vendor")).exists() {
        return "scsi".into();
    }
    "unknown".into()
}

/// `/sys/block/*/queue/scheduler` looks like `none [mq-deadline] kyber`.
fn active_scheduler(raw: &str) -> Option<String> {
    raw.split_whitespace()
        .find(|t| t.starts_with('[') && t.ends_with(']'))
        .map(|t| t.trim_matches(['[', ']']).to_string())
        .or_else(|| raw.split_whitespace().next().map(str::to_string))
}

const MOUNT_TABLE: &str = "/proc/self/mounts";

/// A mount point can contain any byte except NUL. One name in an older
/// encoding must not discard the whole table. Every value kept is ASCII.
fn collect_mounts(table: &Path, gaps: &mut Vec<Gap>) -> Vec<Mount> {
    let Ok(raw) = std::fs::read(table) else {
        gaps.push(Gap {
            field: "storage.mounts".into(),
            reason: "mount table unreadable. Filesystem types and network storage are unknown."
                .into(),
        });
        return Vec::new();
    };
    parse_mounts(&String::from_utf8_lossy(&raw))
        .map(|(_, mount)| mount)
        .collect()
}

fn parse_mounts(raw: &str) -> impl Iterator<Item = (&str, Mount)> {
    raw.lines().filter_map(|line| {
        // Linux uses literal spaces. Other whitespace can occur inside
        // a name and must never move the filesystem into another column.
        let mut fields = line.split(' ');
        fields.next()?; // discard the source before allocating
        let target = fields.next()?;
        let fstype = fields.next()?;
        if PSEUDO_FILESYSTEMS.contains(&fstype) || fstype.starts_with("cgroup") {
            return None;
        }
        let options = fields
            .next()?
            .split(',')
            .filter(|flag| PUBLIC_OPTIONS.contains(flag))
            .map(str::to_string)
            .collect();
        let mount = Mount {
            source: REDACTED.into(),
            target: public_target(target).into(),
            fstype: public_fstype(fstype).into(),
            options,
            network_backed: NETWORK_FILESYSTEMS.contains(&fstype),
        };
        Some((target, mount))
    })
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn storage_collects_without_panicking() {
        let mut gaps = Vec::new();
        let s = StorageInfo::collect(&mut gaps);
        // Mounts should always include at least the root filesystem.
        assert!(
            s.mounts.iter().any(|m| m.target == "/"),
            "no root mount found"
        );
    }

    #[test]
    fn pseudo_filesystems_are_excluded() {
        let mounts = collect_mounts(Path::new(MOUNT_TABLE), &mut Vec::new());
        assert!(!mounts.iter().any(|m| m.fstype == "proc"));
        assert!(!mounts.iter().any(|m| m.fstype == "sysfs"));
        assert!(!mounts.iter().any(|m| m.fstype.starts_with("cgroup")));
    }

    #[test]
    fn embedded_whitespace_cannot_change_mount_classification() {
        for separator in ["\r", "\x0c", "\u{00a0}"] {
            let raw = format!("dev{separator}/ /private{separator}ext4 nfs4 rw,hard 0 0\n");
            let (target, mount) = parse_mounts(&raw).next().unwrap();
            assert_eq!(target, format!("/private{separator}ext4"));
            assert!(mount.network_backed);
            assert_eq!(mount.fstype, "nfs4");
            assert_eq!(mount.options, ["rw", "hard"]);
        }
    }

    #[test]
    fn a_mount_name_that_is_not_utf8_does_not_discard_the_table() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        std::fs::create_dir(&root).unwrap();
        let table = root.join("mounts");
        let mut raw = b"/dev/sda1 / xfs rw 0 0\n/dev/sdb1 /srv/m".to_vec();
        raw.extend(b"\xfasica ext4 ro 0 0\nhost:/x /mnt nfs4 rw 0 0\n");
        std::fs::write(&table, raw).unwrap();
        let mut gaps = Vec::new();
        let mounts = collect_mounts(&table, &mut gaps);
        let types: Vec<_> = mounts.iter().map(|m| m.fstype.as_str()).collect();
        assert_eq!(types, ["xfs", "ext4", "nfs4"]);
        assert_eq!(mounts[0].target, "/");
        assert!(mounts[2].network_backed && gaps.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
        assert!(collect_mounts(&table, &mut gaps).is_empty());
        assert_eq!(gaps[0].field, "storage.mounts");
    }

    #[test]
    fn a_hidden_multipath_member_is_not_a_device() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        for (name, hidden) in [("nvme0n1", "0"), ("nvme0c0n1", "1"), ("nvme0c1n1", "1")] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("hidden"), hidden).unwrap();
            std::fs::write(root.join(name).join("size"), "2048").unwrap();
        }
        // Kernels before 4.15 have no such file.
        std::fs::create_dir(root.join("sda")).unwrap();
        let devices = collect_devices(&root);
        let names: Vec<_> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["nvme0n1", "sda"]);
        assert_eq!(devices[0].size_bytes, 1 << 20);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mount_collection_discards_private_fields_before_storing_anything() {
        let raw = concat!(
            "/dev/mapper/private-vg / ext4 rw,relatime,data=ordered 0 0\n",
            "192.0.2.1:/private /home/alice nfs4 rw,addr=192.0.2.1,hard 0 0\n",
            "//server/share /home/alice/my\\040share cifs ro,username=alice,uid=42,password=secret 0 0\n",
            "overlay /var/lib/private overlay rw,lowerdir=/home/alice,upperdir=/private 0 0\n",
            "alice@example.com /home/alice/cloud fuse.alice rw,private 0 0\n",
        );
        let storage = StorageInfo {
            devices: vec![],
            mounts: parse_mounts(raw).map(|(_, mount)| mount).collect(),
            complex_stack: true,
            stack_indicators: vec![],
            md_raid: None,
        };
        assert_eq!(storage.mounts.len(), 5);
        assert!(storage.mounts.iter().all(|m| !m.is_private()));
        assert_eq!(storage.mounts[0].target, "/");
        assert_eq!(
            storage.mounts[0].options,
            ["rw", "relatime", "data=ordered"]
        );
        assert!(storage.mounts[1].network_backed);
        assert_eq!(storage.mounts[1].options, ["rw", "hard"]);
        assert_eq!(storage.mounts[2].options, ["ro"]);
        assert_eq!(storage.mounts[4].fstype, REDACTED);

        // Local mount resolution must still pick the deepest mount. It must
        // not silently use a different snapshot when the mount table changes.
        let path = std::path::Path::new("/home/alice/my share/test");
        let local = storage.lookup_local_mount(path, raw).expect("local mount");
        assert_eq!(local.fstype, "cifs");
        assert_eq!(local.target, REDACTED);
        assert!(storage
            .lookup_local_mount(path, &raw.replace("cifs", "xfs"))
            .is_none());
    }

    #[test]
    fn legacy_mounts_are_private_by_default_even_in_debug_and_reveal() {
        use crate::redact::{with_legacy_mounts, with_policy, RedactionPolicy};
        let raw = serde_json::json!({
            "source": "//alice@192.0.2.1/private",
            "target": "/home/alice/share",
            "fstype": "cifs",
            "options": ["rw", "password=secret", "uid=42", "noatime", "rw=private"],
            "network_backed": true,
        });
        let mount: Mount = serde_json::from_value(raw.clone()).expect("mount");
        assert!(mount.is_private());
        let safe = serde_json::json!({
            "source": REDACTED, "target": REDACTED, "fstype": "cifs",
            "options": ["rw", "noatime"], "network_backed": true,
        });
        assert_eq!(serde_json::to_value(&mount).expect("default"), safe);
        with_policy(RedactionPolicy::Reveal, || {
            assert_eq!(serde_json::to_value(&mount).expect("local"), safe);
            assert!(!format!("{mount:?}").contains("alice"));
            with_legacy_mounts(|| {
                assert_eq!(serde_json::to_value(&mount).expect("historical"), raw);
                assert!(!format!("{mount:?}").contains("secret"));
            });
        });
        let safe: Mount = serde_json::from_value(safe).expect("safe mount");
        assert!(!safe.is_private());
        assert_eq!(
            serde_json::to_value(&mount).expect("default"),
            serde_json::to_value(&safe).expect("safe")
        );
    }

    #[test]
    fn scheduler_parsing_picks_the_active_one() {
        assert_eq!(
            active_scheduler("none [mq-deadline] kyber").as_deref(),
            Some("mq-deadline")
        );
        assert_eq!(active_scheduler("[none]").as_deref(), Some("none"));
        assert_eq!(active_scheduler("none").as_deref(), Some("none"));
    }

    #[test]
    fn transport_classification() {
        assert_eq!(classify_transport("nvme0n1", "/nonexistent"), "nvme");
        assert_eq!(classify_transport("vda", "/nonexistent"), "virtio");
        assert_eq!(classify_transport("md0", "/nonexistent"), "md");
        assert_eq!(classify_transport("sda", "/nonexistent"), "unknown");
    }

    #[test]
    fn a_zero_inode_limit_differs_from_a_depleted_pool() {
        assert_eq!(WriteCapacity::from_counts(2, 1024, 0, 0).inodes, None);
        let full = WriteCapacity::from_counts(2, 1024, 42, 0);
        assert_eq!(full.inodes, Some(0));
        assert_eq!(full.bytes, Some(2048));
        let overflow = WriteCapacity::from_counts(u64::MAX, 4096, 42, 9);
        assert_eq!(overflow.bytes, None);
        assert_eq!(overflow.inodes, Some(9));
    }

    #[test]
    fn available_space_is_readable_and_bounded() {
        let free = StorageInfo::available_bytes_for(std::path::Path::new("/tmp"))
            .expect("statvfs on /tmp should succeed");
        assert!(free > 0, "no free space reported on /tmp");
    }

    #[test]
    fn only_missing_directories_can_fall_back_to_parent_space() {
        use std::path::Path;
        assert_eq!(
            StorageInfo::existing_directory_or_ancestor(Path::new("/proc/self/status/no-such-dir")),
            None
        );
        assert_eq!(
            StorageInfo::existing_directory_or_ancestor(Path::new("/proc/self/status")),
            None
        );
        assert_eq!(
            StorageInfo::existing_directory_or_ancestor(Path::new("/proc/self")),
            None
        );
        assert_eq!(
            StorageInfo::existing_directory_or_ancestor(Path::new("/proc/darcbench-missing/child")),
            Some(Path::new("/proc"))
        );
    }

    #[test]
    fn available_space_is_none_for_a_missing_path() {
        assert!(StorageInfo::available_bytes_for(std::path::Path::new(
            "/definitely/not/a/real/path/darcbench"
        ))
        .is_none());
    }

    #[test]
    fn mount_for_resolves_the_longest_prefix() {
        let mut gaps = Vec::new();
        let s = StorageInfo::collect(&mut gaps);
        let m = s
            .mount_for(std::path::Path::new("/tmp"))
            .expect("a mount backs /tmp");
        assert!(std::path::Path::new("/tmp").starts_with(&m.target));
    }

    #[test]
    fn network_filesystems_are_flagged() {
        let m = Mount {
            source: "10.0.0.1:/export".into(),
            target: "/mnt/data".into(),
            fstype: "nfs4".into(),
            options: vec!["rw".into()],
            network_backed: NETWORK_FILESYSTEMS.contains(&"nfs4"),
        };
        assert!(m.network_backed);
        // Types as the mount table spells them. An unknown FUSE client stays
        // private and unclassified.
        let raw = "host:/vol /srv fuse.glusterfs rw 0 0\n\
                   ceph-fuse /srv fuse.ceph-fuse rw 0 0\n\
                   share /srv virtiofs rw 0 0\n\
                   x /srv fuse.private-name rw 0 0\n";
        let seen: Vec<_> = parse_mounts(raw)
            .map(|(_, m)| (m.fstype, m.network_backed))
            .collect();
        assert_eq!(
            seen,
            [
                ("fuse.glusterfs".into(), true),
                ("fuse.ceph-fuse".into(), true),
                ("virtiofs".into(), true),
                (REDACTED.to_string(), false),
            ]
        );
    }
}
