//! Read-only Linux software RAID activity. No array names, device paths,
//! serials or free-form kernel text are added to the activity report.

use super::{BlockDevice, StorageInfo};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Counts can overlap. A degraded array can be rebuilding and a known
/// action can coexist with an unreadable redundancy counter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdRaid {
    pub arrays: usize,
    pub checking: usize,
    pub rebuilding: usize,
    pub degraded: usize,
    pub unknown: usize,
    /// Arrays with an observed positive mismatch counter. This is a
    /// diagnostic only. It neither proves corruption nor dates the check.
    #[serde(default, skip_serializing_if = "no_reports")]
    pub mismatch_reports: usize,
}

fn no_reports(count: &usize) -> bool {
    *count == 0
}

impl MdRaid {
    pub fn busy_or_degraded(self) -> bool {
        self.checking > 0 || self.rebuilding > 0 || self.degraded > 0
    }

    fn observe(&mut self, level: Option<&str>, action: Option<&str>, degraded: Option<&str>) {
        self.arrays += 1;
        // Non-redundant personalities need not have either attribute.
        let plain = matches!(level, Some("linear" | "raid0"));
        let mut incomplete = false;
        match action {
            Some("idle") => {}
            Some("check") => self.checking += 1,
            Some("recover" | "recovery" | "resync" | "reshape" | "repair") => self.rebuilding += 1,
            None if plain => {}
            _ => incomplete = true,
        }
        match degraded.and_then(|v| v.parse::<u32>().ok()) {
            Some(0) => {}
            Some(_) => self.degraded += 1,
            None if plain && degraded.is_none() => {}
            None => incomplete = true,
        }
        self.unknown += usize::from(incomplete);
    }
}

pub(super) fn collect(
    root: &Path,
    devices: &[BlockDevice],
    mdstat: Option<&str>,
) -> Option<MdRaid> {
    let names = md_names(devices);
    scan(root, &names, mdstat)
}

fn md_names(devices: &[BlockDevice]) -> Vec<String> {
    devices
        .iter()
        .filter(|d| d.transport == "md")
        .map(|d| d.name.clone())
        .collect()
}

fn scan(root: &Path, names: &[String], mdstat: Option<&str>) -> Option<MdRaid> {
    let mut state = MdRaid::default();
    for name in names {
        // These are directory entries obtained from read_dir. Never build
        // a path from an imported inventory or a name from /proc/mdstat.
        let dir = root.join(name).join("md");
        let read = |field| crate::readings::text::<256, _>(dir.join(field), str::to_owned).ok();
        let level = read("level");
        let action = read("sync_action");
        let degraded = read("degraded");
        if read("mismatch_cnt").is_some_and(|s| s.trim().parse::<u64>().is_ok_and(|n| n > 0)) {
            state.mismatch_reports += 1;
        }
        state.observe(
            level.as_deref().map(str::trim),
            action.as_deref().map(str::trim),
            degraded.as_deref().map(str::trim),
        );
    }
    // A container can expose /proc/mdstat while hiding some sysfs devices.
    for line in mdstat.unwrap_or_default().lines() {
        let mut fields = line.split_ascii_whitespace();
        if let Some(name) = fields.next() {
            if name.starts_with("md")
                && fields.next() == Some(":")
                && !names.iter().any(|d| d == name)
            {
                state.observe(None, None, None);
            }
        }
    }
    (state.arrays != 0).then_some(state)
}

/// The live sampler only needs to revisit Linux MD when the run began with
/// visible, idle arrays and complete coverage. A disappearance or a different
/// set of names must not pass as a return to idle.
pub struct MdMonitor {
    expected: Vec<String>,
}

impl MdMonitor {
    pub fn for_storage(storage: &StorageInfo) -> Option<Self> {
        let md = storage.md_raid?;
        if md.unknown != 0 || md.busy_or_degraded() {
            return None;
        }
        Some(Self {
            expected: md_names(&storage.devices),
        })
    }

    pub fn remains_idle(&self) -> bool {
        crate::readings::text::<4096, _>("/proc/mdstat", |s| {
            self.check(Path::new("/sys/block"), Some(s))
        })
        .unwrap_or_else(|_| self.check(Path::new("/sys/block"), None))
    }

    fn check(&self, root: &Path, mdstat: Option<&str>) -> bool {
        let Ok(entries) = std::fs::read_dir(root) else {
            return false;
        };
        let mut names = vec![];
        for entry in entries {
            let Ok(entry) = entry else { return false };
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(b"md") {
                let Ok(name) = name.into_string() else {
                    return false;
                };
                names.push(name);
            }
        }
        names.sort_unstable();
        names == self.expected
            && scan(root, &names, mdstat)
                .is_some_and(|md| md.unknown == 0 && !md.busy_or_degraded())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_checks_recovery_and_missing_evidence_independently() {
        let mut state = MdRaid::default();
        for action in ["idle", "check", "recover", "resync", "reshape", "repair"] {
            state.observe(Some("raid1"), Some(action), Some("0"));
        }
        state.observe(Some("raid5"), Some("recover"), Some("1"));
        state.observe(Some("raid10"), Some("check"), None);
        state.observe(Some("raid0"), None, None);
        assert_eq!(
            state,
            MdRaid {
                arrays: 9,
                checking: 2,
                rebuilding: 5,
                degraded: 1,
                unknown: 1,
                mismatch_reports: 0,
            }
        );
        for action in [None, Some(""), Some("frozen"), Some("unrecognised")] {
            let mut md = MdRaid::default();
            md.observe(Some("raid1"), action, Some("bad"));
            assert_eq!(md.unknown, 1);
            assert!(!md.busy_or_degraded());
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_live_check_stops_on_maintenance_visibility_loss_or_a_changed_array() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        let md = root.join("md0/md");
        std::fs::create_dir_all(&md).unwrap();
        let write = |key: &str, value: &str| std::fs::write(md.join(key), value).unwrap();
        write("level", "raid1\n");
        write("degraded", "0\n");
        write("sync_action", "idle\n");
        write("mismatch_cnt", "128\n");
        let monitor = MdMonitor {
            expected: vec!["md0".into()],
        };
        let proc = Some("md0 : active raid1");
        let retained = scan(&root, &monitor.expected, proc).unwrap();
        assert_eq!(retained.mismatch_reports, 1);
        assert!(monitor.check(&root, proc));
        assert!(!monitor.check(&root, Some("md1 : active raid1")));
        write("sync_action", "check");
        assert!(!monitor.check(&root, proc));
        write("sync_action", "idle");
        write("degraded", "1");
        assert!(!monitor.check(&root, proc));
        std::fs::remove_file(md.join("degraded")).unwrap();
        assert!(!monitor.check(&root, proc));
        write("degraded", "0");
        std::fs::rename(root.join("md0"), root.join("md1")).unwrap();
        assert!(!monitor.check(&root, None));
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!monitor.check(&root, None));
    }

    #[test]
    fn a_proc_only_array_cannot_look_idle_or_supply_a_sysfs_path() {
        let root = Path::new("/unused");
        assert_eq!(collect(root, &[], None), None);
        assert_eq!(
            collect(
                root,
                &[],
                Some("Personalities : [raid1]\nunused devices: <none>")
            ),
            None
        );
        let proc = "md0 : active raid1\n  [>...] check = 3%\nmd_d2 : active raid1";
        assert_eq!(
            collect(root, &[], Some(proc)),
            Some(MdRaid {
                arrays: 2,
                unknown: 2,
                ..MdRaid::default()
            })
        );
    }
}
