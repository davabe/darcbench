//! Narrow Linux MD RAID1 observation. The array and the two visible leaf
//! disks must all be identifiable. No device nodes or superblocks are read.
//! See https://docs.kernel.org/admin-guide/md.html and drivers/md/md.c.

use super::{block_extent, read_bounded, BlockExtent};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// The array is used whole. Member order is MD slot order. The device
/// names identify kernel slots only, even if the guest calls them NVMe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mirror {
    pub(super) name: String,
    pub(super) disk_bytes: u64,
    metadata_version: String,
    bitmap_chunk_bytes: Option<u64>,
    raid1: [Member; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    extent: BlockExtent,
    offset_bytes: u64,
    usable_bytes: u64,
}

fn array_name(name: &str) -> bool {
    name.strip_prefix("md")
        .and_then(|suffix| suffix.parse::<u32>().ok())
        .is_some_and(|n| name == format!("md{n}"))
}

fn field(path: &Path, key: &str) -> Option<String> {
    Some(read_bounded(path.join(key), 64)?.trim().to_owned())
}

fn bytes(path: &Path, key: &str, unit: u64) -> Option<u64> {
    field(path, key)?.parse::<u64>().ok()?.checked_mul(unit)
}

impl Member {
    fn covers(&self, length: u64) -> bool {
        self.extent.is_canonical()
            && self.offset_bytes > 0
            && self.offset_bytes.is_multiple_of(512)
            && self.usable_bytes.is_multiple_of(1024)
            && self.usable_bytes >= length
            && self
                .offset_bytes
                .checked_add(self.usable_bytes)
                .is_some_and(|end| end <= self.extent.size_bytes)
    }

    fn read(sys: &Path, disk: &Path, slot: &str) -> Option<Self> {
        let role = disk.join("md").join(format!("rd{slot}"));
        if field(&role, "slot")? != slot
            || field(&role, "state")? != "in_sync"
            || field(&role, "recovery_start")? != "none"
            || !field(&role, "bad_blocks")?.is_empty()
            || !field(&role, "unacknowledged_bad_blocks")?.is_empty()
        {
            return None;
        }
        let member = fs::canonicalize(role.join("block")).ok()?;
        let dev = field(&member, "dev")?;
        let (major, minor) = dev.split_once(':')?;
        let pair = (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?);
        if dev != format!("{}:{}", pair.0, pair.1)
            || fs::canonicalize(sys.join("dev/block").join(&dev)).ok()? != member
            || fs::canonicalize(disk.join("slaves").join(member.file_name()?)).ok()? != member
        {
            return None;
        }

        // MD offsets count sectors. rdev_size_show reports KiB.
        Some(Self {
            extent: block_extent(sys, &dev)?,
            offset_bytes: bytes(&role, "offset", 512)?,
            usable_bytes: bytes(&role, "size", 1024)?,
        })
    }
}

impl Mirror {
    pub(super) fn inventory(&self) -> [(&str, u64); 3] {
        let [a, b] = &self.raid1;
        [
            (&self.name, self.disk_bytes),
            (&a.extent.name, a.extent.disk_bytes),
            (&b.extent.name, b.extent.disk_bytes),
        ]
    }

    pub(super) fn is_canonical(&self) -> bool {
        array_name(&self.name)
            && self.metadata_version == "1.2"
            && self.disk_bytes > 0
            && self.disk_bytes.is_multiple_of(1024)
            && self
                .bitmap_chunk_bytes
                .is_none_or(|n| n >= 512 && n.is_power_of_two())
            && self.raid1[0].extent.name != self.raid1[1].extent.name
            && self.raid1.iter().all(|m| m.covers(self.disk_bytes))
    }

    pub(super) fn observe(sys: &Path, dev: &str) -> Option<Self> {
        let disk = fs::canonicalize(sys.join("dev/block").join(dev)).ok()?;
        let name = disk.file_name()?.to_str()?;
        if !array_name(name)
            || field(&disk, "dev")? != dev
            || fs::canonicalize(sys.join("block").join(name)).ok()? != disk
            || disk.join("partition").try_exists().ok()?
            || fs::read_dir(disk.join("slaves")).ok()?.count() != 2
        {
            return None;
        }
        let md = disk.join("md");
        let disk_bytes = bytes(&disk, "size", 512)?;
        // md/size_show divides component sectors by two, even where
        // historical sysfs documentation described a sector count.
        if field(&md, "level")? != "raid1"
            || field(&md, "raid_disks")? != "2"
            || field(&md, "degraded")? != "0"
            || field(&md, "sync_action")? != "idle"
            || field(&md, "resync_start")? != "none"
            || field(&md, "reshape_position")? != "none"
            || field(&md, "mismatch_cnt")? != "0"
            || !matches!(
                field(&md, "array_state")?.as_str(),
                "clean" | "active" | "active-idle"
            )
            || bytes(&md, "component_size", 1024)? != disk_bytes
        {
            return None;
        }
        let bitmap_chunk_bytes = match field(&md, "consistency_policy")?.as_str() {
            "resync" if field(&md, "bitmap/location")? == "none" => None,
            "bitmap"
                if field(&md, "bitmap/metadata")? == "internal"
                    && field(&md, "bitmap/location")?.parse::<i64>().ok()? != 0 =>
            {
                Some(bytes(&md, "bitmap/chunksize", 1)?)
            }
            _ => return None,
        };
        let mirror = Self {
            name: name.to_owned(),
            disk_bytes,
            metadata_version: field(&md, "metadata_version")?,
            bitmap_chunk_bytes,
            raid1: [
                Member::read(sys, &disk, "0")?,
                Member::read(sys, &disk, "1")?,
            ],
        };
        mirror.is_canonical().then_some(mirror)
    }
}
