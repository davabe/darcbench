//! Resolve the open scratch file without retaining paths, mount IDs or sources.
//! A Linux block name identifies a guest-visible slot, not physical media.

use std::fs::{self, File};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::PUBLIC_OPTIONS_V1;

mod raid1;

/// Preserve the exact JSON representation of the original leaf extent.
/// Both variants reject unknown fields and require distinct device shapes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Backing {
    Leaf(BlockExtent),
    Mirror(Box<raid1::Mirror>),
}

impl Backing {
    fn observe(sys: &Path, dev: &str) -> Option<Self> {
        block_extent(sys, dev).map(Self::Leaf).or_else(|| {
            raid1::Mirror::observe(sys, dev).map(|mirror| Self::Mirror(Box::new(mirror)))
        })
    }

    fn is_canonical(&self) -> bool {
        match self {
            Self::Leaf(disk) => disk.is_canonical(),
            Self::Mirror(array) => array.is_canonical(),
        }
    }
}

/// Public subset of the mount that holds the open file. Keep the mount flags
/// separate from superblock options, especially for bind mounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScratchMount {
    pub filesystem: String,
    mount_options: Vec<String>,
    super_options: Vec<String>,
    device: Option<Backing>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockExtent {
    name: String,
    disk_bytes: u64,
    partition: Option<u32>,
    start_bytes: u64,
    size_bytes: u64,
}

impl ScratchMount {
    /// The file may already have been unlinked. A longest path match can
    /// select a different mount, even another bind of the same filesystem.
    pub fn observe(file: &File) -> Option<Self> {
        let dev = file.metadata().ok()?.dev();
        let device = format!("{}:{}", rustix::fs::major(dev), rustix::fs::minor(dev));
        let info = read_bounded(format!("/proc/self/fdinfo/{}", file.as_raw_fd()), 16 * 1024)?;
        let table = read_bounded("/proc/self/mountinfo", 2 << 20)?;
        resolve(&info, &table, &device, Path::new("/sys"))
    }

    /// Validate untrusted, decoded evidence without consulting this host.
    pub fn is_canonical(&self) -> bool {
        let valid_options = |items: &[String]| {
            items
                .iter()
                .all(|o| PUBLIC_OPTIONS_V1.contains(&o.as_str()))
                && items.windows(2).all(|pair| pair[0] < pair[1])
                && items.iter().any(|o| o == "rw")
                && !items.iter().any(|o| o == "ro")
                && no_conflicts(items)
        };
        public_filesystem(&self.filesystem)
            && valid_options(&self.mount_options)
            && valid_options(&self.super_options)
            && self
                .device
                .as_ref()
                .is_none_or(|d| single_device(&self.filesystem) && d.is_canonical())
    }

    pub fn has_device(&self) -> bool {
        self.device.is_some()
    }

    /// Admission to the signed evidence contract starts with storage.mixed 3.1.3.
    pub fn is_mirror(&self) -> bool {
        matches!(self.device, Some(Backing::Mirror(_)))
    }

    /// Count a mirror's logical capacity once, never sum the two members.
    pub fn extent_bytes(&self) -> Option<u64> {
        match self.device.as_ref()? {
            Backing::Leaf(disk) => Some(disk.size_bytes),
            Backing::Mirror(array) => Some(array.disk_bytes),
        }
    }

    /// Retain the mount policy when the device claim cannot be supported.
    pub fn without_device(mut self) -> Self {
        self.device = None;
        self
    }

    /// Each required slot must occur exactly once with the observed capacity.
    pub fn matches_inventory<'a>(&self, devices: impl IntoIterator<Item = (&'a str, u64)>) -> bool {
        let required: &[(&str, u64)] = match &self.device {
            Some(Backing::Leaf(disk)) => &[(disk.name.as_str(), disk.disk_bytes)],
            Some(Backing::Mirror(array)) => &array.inventory(),
            None => return false,
        };
        let mut seen = [false; 3];
        for (name, size) in devices {
            if let Some(index) = required.iter().position(|(slot, _)| *slot == name) {
                if seen[index] || size != required[index].1 {
                    return false;
                }
                seen[index] = true;
            }
        }
        seen[..required.len()].iter().all(|matched| *matched)
    }
}

fn read_bounded(path: impl AsRef<Path>, limit: usize) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut chunk = [0; 8192];
    let mut data = Vec::with_capacity(limit.min(chunk.len()));
    loop {
        let n = file.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        if n > limit - data.len() {
            return None;
        }
        data.extend_from_slice(&chunk[..n]);
    }
    // Only ASCII fields are used. A private name can contain arbitrary
    // bytes. Avoid a second copy of the full table for lossy conversion.
    for byte in &mut data {
        if !byte.is_ascii() {
            *byte = b'?';
        }
    }
    String::from_utf8(data).ok()
}

fn no_conflicts(items: &[String]) -> bool {
    const EXCLUSIVE: &[&[&str]] = &[
        &["atime", "noatime", "relatime", "strictatime"],
        &["data=ordered", "data=journal", "data=writeback"],
        &["discard", "discard=async", "nodiscard"],
        &["sync", "async"],
        &["barrier", "nobarrier"],
        &["hard", "soft"],
        &["tcp", "udp"],
    ];
    EXCLUSIVE.iter().all(|group| {
        items
            .iter()
            .filter(|o| group.contains(&o.as_str()))
            .nth(1)
            .is_none()
    })
}

fn auxiliary_device(raw: &str) -> bool {
    raw.split(',').any(|flag| {
        matches!(
            flag.split('=').next(),
            Some("logdev" | "rtdev" | "journal_dev" | "journal_path")
        )
    })
}

fn public_filesystem(kind: &str) -> bool {
    matches!(
        kind,
        "ext2"
            | "ext3"
            | "ext4"
            | "xfs"
            | "btrfs"
            | "zfs"
            | "overlay"
            | "tmpfs"
            | "ramfs"
            | "hugetlbfs"
            | "vfat"
            | "exfat"
            | "ntfs"
            | "ntfs3"
            | "f2fs"
            | "fuseblk"
            | "bcachefs"
            | "jfs"
            | "reiserfs"
            | "nfs"
            | "nfs4"
            | "cifs"
            | "smb3"
            | "ceph"
            | "9p"
    )
}

fn single_device(kind: &str) -> bool {
    // Exclude filesystems that can span devices or use a synthetic st_dev.
    matches!(
        kind,
        "ext2" | "ext3" | "ext4" | "xfs" | "vfat" | "exfat" | "ntfs" | "ntfs3"
    )
}

fn options(raw: &str) -> Vec<String> {
    let mut flags = Vec::new();
    for flag in raw.split(',') {
        if PUBLIC_OPTIONS_V1.contains(&flag) && !flags.iter().any(|s| s == flag) {
            flags.push(flag.to_string());
        }
    }
    flags.sort_unstable();
    flags
}

fn resolve(info: &str, table: &str, dev: &str, sys: &Path) -> Option<ScratchMount> {
    let mut ids = info.lines().filter_map(|line| line.strip_prefix("mnt_id:"));
    let id = ids.next()?.trim().parse::<u64>().ok()?;
    if id == 0 || ids.next().is_some() {
        return None;
    }
    let mut rows = table
        .lines()
        .filter(|row| row.split(' ').next().and_then(|s| s.parse::<u64>().ok()) == Some(id));
    let (before, after) = rows.next()?.split_once(" - ")?;
    // Escaped spaces delimit neither mount paths nor sources. Carriage
    // returns and form feeds inside them are ordinary filename bytes.
    let mut fields = before.split(' ');
    if rows.next().is_some() || fields.nth(2)? != dev {
        return None;
    }
    let mount_flags = fields.nth(2)?;
    let mut tail = after.split(' ');
    let kind = tail.next()?;
    let super_flags = tail.nth(1)?;
    if !public_filesystem(kind) || tail.next().is_some() {
        return None;
    }
    // Detect visible auxiliary devices *before* dropping private values.
    let eligible =
        single_device(kind) && !auxiliary_device(mount_flags) && !auxiliary_device(super_flags);
    let target = ScratchMount {
        filesystem: kind.into(),
        mount_options: options(mount_flags),
        super_options: options(super_flags),
        device: if eligible {
            Backing::observe(sys, dev)
        } else {
            None
        },
    };
    target.is_canonical().then_some(target)
}

fn kernel_disk(name: &str) -> bool {
    let decimal = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.len() <= 32
        && (["sd", "vd", "xvd"].iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|s| {
                (1..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase())
            })
        }) || name.strip_prefix("mmcblk").is_some_and(decimal)
            || name
                .strip_prefix("nvme")
                .and_then(|s| s.split_once('n'))
                .is_some_and(|(unit, ns)| decimal(unit) && decimal(ns)))
}

impl BlockExtent {
    fn is_canonical(&self) -> bool {
        kernel_disk(&self.name)
            && self.size_bytes > 0
            && [self.disk_bytes, self.start_bytes, self.size_bytes]
                .iter()
                .all(|v| v.is_multiple_of(512))
            && self
                .start_bytes
                .checked_add(self.size_bytes)
                .is_some_and(|end| end <= self.disk_bytes)
            && match self.partition {
                Some(n) => n > 0,
                None => self.start_bytes == 0 && self.size_bytes == self.disk_bytes,
            }
    }
}

fn block_extent(sys: &Path, dev: &str) -> Option<BlockExtent> {
    // dev is formatted from the descriptor's major/minor, never a mount source.
    let entry = fs::canonicalize(sys.join("dev/block").join(dev)).ok()?;
    if read_bounded(entry.join("dev"), 64)?.trim() != dev {
        return None;
    }
    let sectors = |file| {
        read_bounded(file, 64)?
            .trim()
            .parse::<u64>()
            .ok()?
            .checked_mul(512)
    };
    let number = entry.join("partition");
    let (disk, partition, start_bytes) = if number.try_exists().ok()? {
        let n = read_bounded(number, 64)?.trim().parse().ok()?;
        (entry.parent()?, Some(n), sectors(entry.join("start"))?)
    } else {
        (entry.as_path(), None, 0)
    };
    let name = disk.file_name()?.to_str()?;
    if !kernel_disk(name)
        || fs::canonicalize(sys.join("block").join(name)).ok()? != disk
        || fs::read_dir(disk.join("slaves")).ok()?.next().is_some()
    {
        return None;
    }
    let extent = BlockExtent {
        name: name.to_string(),
        disk_bytes: sectors(disk.join("size"))?,
        partition,
        start_bytes,
        size_bytes: sectors(entry.join("size"))?,
    };
    extent.is_canonical().then_some(extent)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt};
    use std::path::PathBuf;

    mod mirrors;

    const INFO: &str = "pos:\t0\nmnt_id:\t42\nino:\t12345\n";
    const TABLE: &str = concat!(
        "42 3 253:0 /alice /private\\040test rw,noatime,nosuid,noatime shared:1 - ext4 /dev/secret rw,data=ordered,password=secret\n",
        "43 3 253:0 / /private\\040test rw,relatime - ext4 /dev/secret rw\n"
    );

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new() -> Self {
            let id = darcbench_protocol::RunId::try_new().unwrap();
            let path = std::env::temp_dir().join(format!("darcbench-mount-{id}"));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn descriptor_selects_one_bind_and_excludes_private_mount_data() {
        let sys = Sandbox::new();
        let mount = resolve(INFO, TABLE, "253:0", &sys.0).unwrap();
        assert_eq!(
            serde_json::to_value(&mount).unwrap(),
            serde_json::json!({
                "filesystem": "ext4", "mount_options": ["noatime", "nosuid", "rw"],
                "super_options": ["data=ordered", "rw"], "device": null,
            })
        );
        let other = resolve("mnt_id: 43", TABLE, "253:0", &sys.0).unwrap();
        assert_eq!(other.mount_options, ["relatime", "rw"]);
        assert_ne!(other, mount);
        for bad in ["mnt_id: z", "mnt_id: 2", "", "mnt_id: 42\nmnt_id: 42"] {
            assert!(resolve(bad, TABLE, "253:0", &sys.0).is_none());
        }
        assert!(resolve(INFO, TABLE, "253:1", &sys.0).is_none());
        assert!(resolve(INFO, &TABLE.repeat(2), "253:0", &sys.0).is_none());
        assert!(resolve(INFO, &TABLE.replace("ext4", "fuse.secret"), "253:0", &sys.0).is_none());
        assert!(resolve(INFO, &TABLE.replace("rw", "ro"), "253:0", &sys.0).is_none());
    }

    #[test]
    fn private_fields_cannot_change_the_mount_policy() {
        let sys = Sandbox::new();
        let expected = resolve(INFO, TABLE, "253:0", &sys.0).unwrap();
        for separator in ["\r", "\x0c", "\u{00a0}"] {
            let table = TABLE
                .replace("/alice", &format!("/alice{separator}rw,relatime"))
                .replace("/dev/secret", &format!("/dev/secret{separator}rw,discard"));
            assert_eq!(
                resolve(INFO, &table, "253:0", &sys.0).as_ref(),
                Some(&expected)
            );
        }
        for options in [
            "ro,rw",
            "noatime,relatime",
            "data=journal,data=ordered",
            "data=writeback,data=ordered",
            "discard,nodiscard",
            "sync,async",
            "barrier,nobarrier",
            "hard,soft",
            "tcp,udp",
        ] {
            let table = TABLE.replace("data=ordered", options);
            assert!(
                resolve(INFO, &table, "253:0", &sys.0).is_none(),
                "{options}"
            );
        }
    }

    #[test]
    fn bounded_reads_accept_private_non_utf8_names_and_refuse_truncated_tables() {
        let root = Sandbox::new();
        let path = root.0.join("table");
        let mut raw = TABLE.as_bytes().to_vec();
        raw[TABLE.find("alice").unwrap()] = 0xff;
        fs::write(&path, &raw).unwrap();
        let table = read_bounded(&path, raw.len()).unwrap();
        assert_eq!(
            resolve(INFO, &table, "253:0", &root.0),
            resolve(INFO, TABLE, "253:0", &root.0)
        );
        assert!(read_bounded(&path, raw.len() - 1).is_none());
    }

    #[test]
    fn only_unambiguous_block_extents_can_be_bound() {
        let root = Sandbox::new();
        let sys = &root.0;
        let disk = sys.join("devices/fake/block/vda");
        let part = disk.join("vda1");
        for dir in [
            disk.join("slaves"),
            part.clone(),
            sys.join("block"),
            sys.join("dev/block"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        symlink(&disk, sys.join("block/vda")).unwrap();
        symlink(&disk, sys.join("dev/block/253:0")).unwrap();
        symlink(&part, sys.join("dev/block/253:1")).unwrap();
        fs::write(disk.join("size"), "4096\n").unwrap();
        fs::write(disk.join("dev"), "253:0\n").unwrap();
        fs::write(part.join("size"), "2048\n").unwrap();
        fs::write(part.join("dev"), "253:1\n").unwrap();
        fs::write(part.join("start"), "1024\n").unwrap();
        fs::write(part.join("partition"), "1\n").unwrap();
        let whole = resolve(INFO, TABLE, "253:0", sys).unwrap();
        let Backing::Leaf(drive) = whole.device.unwrap() else {
            panic!("expected a direct device");
        };
        assert_eq!(drive.name, "vda");
        assert_eq!(drive.partition, None);
        assert_eq!(drive.size_bytes, 4096 * 512);
        let region = block_extent(sys, "253:1").unwrap();
        assert_eq!(region.partition, Some(1));
        assert_eq!(region.start_bytes, 1024 * 512);
        assert_eq!(region.size_bytes, 2048 * 512);
        assert_eq!(region.disk_bytes, drive.disk_bytes);
        let overlay = resolve(INFO, &TABLE.replace("ext4", "overlay"), "253:0", sys).unwrap();
        assert!(!overlay.has_device());
        for (fs, key) in [
            ("xfs", "logdev"),
            ("xfs", "rtdev"),
            ("ext4", "journal_dev"),
            ("ext4", "journal_path"),
        ] {
            for flag in ["nosuid", "data=ordered"] {
                let table = TABLE
                    .replace("ext4", fs)
                    .replace(flag, &format!("{key}=/dev/private"));
                let mount = resolve(INFO, &table, "253:0", sys).unwrap();
                assert!(!mount.has_device(), "{key}");
                let public = serde_json::to_string(&mount).unwrap();
                assert!(!public.contains("private") && !public.contains(key));
            }
        }
        for start in ["-1", "x", "2049", "18446744073709551615"] {
            fs::write(part.join("start"), start).unwrap();
            assert!(block_extent(sys, "253:1").is_none());
        }
        fs::write(disk.join("slaves/lower"), "").unwrap();
        assert!(block_extent(sys, "253:0").is_none());
        fs::remove_file(disk.join("slaves/lower")).unwrap();
        fs::write(disk.join("dev"), "253:1\n").unwrap();
        assert!(block_extent(sys, "253:0").is_none());
    }

    #[test]
    fn only_known_kernel_disk_names_are_eligible() {
        for name in ["sda", "sdaa", "vdb", "xvda", "mmcblk0", "nvme11n2"] {
            assert!(kernel_disk(name));
        }
        for name in [
            "sda2",
            "vda/secret",
            "nvme4n1p2",
            "dm-0",
            "md0",
            "loop2",
            "sdb-private",
            "nvme2n",
            "sd",
            "nbd0",
        ] {
            assert!(!kernel_disk(name));
        }
    }

    #[test]
    fn live_resolution_does_not_need_the_filename() {
        let root = Sandbox::new();
        let path = root.0.join("test");
        let file = File::create_new(&path).unwrap();
        let before = ScratchMount::observe(&file);
        fs::remove_file(path).unwrap();
        assert_eq!(ScratchMount::observe(&file), before);
        assert!(before.as_ref().is_none_or(ScratchMount::is_canonical));
    }
}
