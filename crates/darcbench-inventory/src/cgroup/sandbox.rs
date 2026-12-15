//! Resource controls on the local service process, as seen by the agent.
//! Runtime flags and inspect configuration fields only describe a request.

use super::{control, invalid, number, Hierarchy, Layout, Version};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

mod counters;
pub use counters::ContainerCounters;

/// The memory controller version determines what the swap bound means.
/// The PID controller can live on a separate hierarchy on a hybrid host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "memory_controller",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ContainerLimits {
    V1 {
        memory_bytes: u64,
        memory_and_swap_bytes: u64,
        pids: u64,
    },
    V2 {
        memory_bytes: u64,
        swap_bytes: u64,
        pids: u64,
    },
}

impl ContainerLimits {
    /// Match both limits independently. On v1 the combined budget still
    /// permits swapping pages out within that budget.
    pub fn matches_request(self, memory: u64, tasks: u64) -> bool {
        match self {
            Self::V1 {
                memory_bytes,
                memory_and_swap_bytes,
                pids,
            } => memory_bytes == memory && memory_and_swap_bytes == memory && pids == tasks,
            Self::V2 {
                memory_bytes,
                swap_bytes,
                pids,
            } => memory_bytes == memory && swap_bytes == 0 && pids == tasks,
        }
    }
}

/// Kernel evidence only. Neither the process ID, container ID nor the
/// controller paths form part of the snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContainerCgroup {
    pub limits: ContainerLimits,
    pub counters: ContainerCounters,
}

impl ContainerCgroup {
    /// Inspect the leaf that actually contains the local service. Require
    /// a full ID on each controller. A shared parent or an agent's own
    /// cgroup is insufficient even if it happens to have matching limits.
    pub fn read(pid: u32, id: &str) -> io::Result<Self> {
        if pid <= 1 || id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let path = format!("/proc/{pid}/cgroup");
        let layout = Layout::for_membership(std::fs::read_to_string(&path)?)?;
        let memory = layout.visible("memory")?.ok_or_else(invalid)?;
        let pids = layout.visible("pids")?.ok_or_else(invalid)?;
        let limits = inspect(&memory, &pids, id, control)?;
        let cpu = layout
            .visible("cpu")
            .ok()
            .flatten()
            .filter(|tree| belongs_to(tree, id));
        let accounting = layout
            .visible("cpuacct")
            .ok()
            .flatten()
            .filter(|tree| belongs_to(tree, id));
        let counters = counters::read(&memory, &pids, cpu.as_ref(), accounting.as_ref(), control)?;
        if std::fs::read_to_string(path)? != layout.membership {
            return Err(invalid());
        }
        Ok(Self { limits, counters })
    }
}

fn belongs_to(tree: &Hierarchy, id: &str) -> bool {
    let Some(name) = tree.leaf.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name == id
        || name.strip_suffix(".scope").is_some_and(|unit| {
            unit.strip_prefix("docker-") == Some(id) || unit.strip_prefix("libpod-") == Some(id)
        })
}

fn inspect(
    memory: &Hierarchy,
    tasks: &Hierarchy,
    id: &str,
    read: impl Fn(&Path) -> io::Result<Option<String>>,
) -> io::Result<ContainerLimits> {
    if !belongs_to(memory, id) || !belongs_to(tasks, id) {
        return Err(invalid());
    }
    // A missing file, an inaccessible file and "max" all fail this proof.
    let required = |file: &Path| number(&read(file)?.ok_or_else(invalid)?);
    let pids = required(&tasks.leaf.join("pids.max"))?;
    match memory.version {
        Version::V1 => Ok(ContainerLimits::V1 {
            memory_bytes: required(&memory.leaf.join("memory.limit_in_bytes"))?,
            memory_and_swap_bytes: required(&memory.leaf.join("memory.memsw.limit_in_bytes"))?,
            pids,
        }),
        Version::V2 => Ok(ContainerLimits::V2 {
            memory_bytes: required(&memory.leaf.join("memory.max"))?,
            swap_bytes: required(&memory.leaf.join("memory.swap.max"))?,
            pids,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn tree(version: Version, name: &str) -> Hierarchy {
        Hierarchy {
            version,
            root: "/sys/fs/cgroup".into(),
            leaf: Path::new("/sys/fs/cgroup/parent").join(name),
        }
    }

    fn values(path: &Path) -> io::Result<Option<String>> {
        Ok(Some(
            match path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(invalid)?
            {
                "pids.max" => "512\n",
                "memory.swap.max" => "0\n",
                "memory.max" | "memory.limit_in_bytes" | "memory.memsw.limit_in_bytes" => {
                    "1073741824\n"
                }
                _ => return Err(invalid()),
            }
            .into(),
        ))
    }

    #[test]
    fn local_identity_is_required_on_both_controllers() {
        for name in [
            ID.to_owned(),
            format!("docker-{ID}.scope"),
            format!("libpod-{ID}.scope"),
        ] {
            let tree = tree(Version::V2, &name);
            let limits = ContainerLimits::V2 {
                memory_bytes: 1 << 30,
                swap_bytes: 0,
                pids: 512,
            };
            assert_eq!(inspect(&tree, &tree, ID, values).ok(), Some(limits));
            assert!(limits.matches_request(1 << 30, 512));
            assert!(!limits.matches_request(1 << 29, 512));
            assert!(!limits.matches_request(1 << 30, 513));
        }
        let owned = tree(Version::V2, ID);
        for name in [
            "/",
            "parent",
            &ID[..12],
            &format!("x-{ID}.scope"),
            &format!("{ID}/task"),
        ] {
            let foreign = tree(Version::V2, name);
            assert!(inspect(&foreign, &owned, ID, values).is_err());
            assert!(inspect(&owned, &foreign, ID, values).is_err());
        }
        assert!(ContainerCgroup::read(1, ID).is_err());
        assert!(ContainerCgroup::read(std::process::id(), "short").is_err());
    }

    #[test]
    fn missing_unlimited_and_unreadable_controls_cannot_confirm_a_limit() {
        let scope = tree(Version::V2, ID);
        for key in ["memory.max", "memory.swap.max", "pids.max"] {
            for value in [
                None,
                Some("max"),
                Some("1 2"),
                Some("-1"),
                Some("18446744073709551616"),
            ] {
                assert!(inspect(&scope, &scope, ID, |path| if path.ends_with(key) {
                    Ok(value.map(str::to_owned))
                } else {
                    values(path)
                })
                .is_err());
            }
            let limits = inspect(&scope, &scope, ID, |path| {
                if path.ends_with(key) {
                    Ok(Some("1024".into()))
                } else {
                    values(path)
                }
            });
            assert!(limits.is_ok_and(|l| !l.matches_request(1 << 30, 512)));
        }
        assert!(inspect(&scope, &scope, ID, |_| Err(invalid())).is_err());
    }

    #[test]
    fn a_v1_combined_limit_is_distinct_from_a_v2_swap_limit() {
        let memory = tree(Version::V1, ID);
        let pids = tree(Version::V2, ID);
        let limits = ContainerLimits::V1 {
            memory_bytes: 1 << 30,
            memory_and_swap_bytes: 1 << 30,
            pids: 512,
        };
        assert_eq!(inspect(&memory, &pids, ID, values).ok(), Some(limits));
        assert!(limits.matches_request(1 << 30, 512));
        let expected = serde_json::json!({
            "memory_controller": "v1", "memory_bytes": 1 << 30,
            "memory_and_swap_bytes": 1 << 30, "pids": 512
        });
        assert_eq!(serde_json::to_value(limits).as_ref().ok(), Some(&expected));
        assert_eq!(
            serde_json::from_value::<ContainerLimits>(expected).ok(),
            Some(limits)
        );
        assert!(inspect(&memory, &pids, ID, |path| {
            if path.ends_with("memory.memsw.limit_in_bytes") {
                Ok(Some("2147483648".into()))
            } else {
                values(path)
            }
        })
        .is_ok_and(|l| !l.matches_request(1 << 30, 512)));
    }
}
