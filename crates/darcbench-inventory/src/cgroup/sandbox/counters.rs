//! Cumulative counters for a single, verified service cgroup. Keep both
//! endpoints so downstream readers can audit every delta. These are leaf
//! observations and cannot establish how much load an ancestor imposed.

use super::{invalid, number, Hierarchy, Version};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerCounters {
    pub memory_current_bytes: u64,
    /// High water mark since the cgroup was created, including startup.
    pub memory_peak_bytes: Option<u64>,
    /// v2 memory.events max, v1 memory.failcnt.
    pub memory_max_events: Option<u64>,
    pub oom_kills: Option<u64>,
    pub pids_max_events: Option<u64>,
    pub cpu_usage_us: Option<u64>,
    pub cpu_throttled_us: Option<u64>,
    pub cpu_throttled_periods: Option<u64>,
}

fn counter(data: Option<&str>, key: &str) -> Option<u64> {
    let mut rows = data?.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next()? == key).then_some(fields)
    });
    let mut fields = rows.next()?;
    let value = number(fields.next()?).ok()?;
    (fields.next().is_none() && rows.next().is_none()).then_some(value)
}

pub(super) fn read(
    memory: &Hierarchy,
    pids: &Hierarchy,
    cpu: Option<&Hierarchy>,
    accounting: Option<&Hierarchy>,
    read: impl Fn(&Path) -> io::Result<Option<String>>,
) -> io::Result<ContainerCounters> {
    let optional = |tree: &Hierarchy, name: &str| read(&tree.leaf.join(name)).ok().flatten();
    let scalar = |tree: &Hierarchy, name: &str| number(&optional(tree, name)?).ok();
    let (usage, peak) = match memory.version {
        Version::V1 => ("memory.usage_in_bytes", "memory.max_usage_in_bytes"),
        Version::V2 => ("memory.current", "memory.peak"),
    };
    let memory_current_bytes = scalar(memory, usage).ok_or_else(invalid)?;
    let events = optional(memory, "memory.events");
    let memory_max_events = match memory.version {
        Version::V1 => scalar(memory, "memory.failcnt"),
        Version::V2 => counter(events.as_deref(), "max"),
    };
    let cpu_stats = cpu.and_then(|tree| optional(tree, "cpu.stat"));
    let cpu_value = |key| counter(cpu_stats.as_deref(), key);
    let cpu_usage_us = match accounting {
        Some(tree) if tree.version == Version::V1 => {
            scalar(tree, "cpuacct.usage").map(|ns| ns / 1_000)
        }
        _ => cpu_value("usage_usec"),
    };
    let cpu_throttled_us = match cpu.map(|tree| tree.version) {
        Some(Version::V1) => cpu_value("throttled_time").map(|ns| ns / 1_000),
        _ => cpu_value("throttled_usec"),
    };
    Ok(ContainerCounters {
        memory_current_bytes,
        memory_peak_bytes: scalar(memory, peak),
        memory_max_events,
        oom_kills: counter(events.as_deref(), "oom_kill"),
        pids_max_events: counter(optional(pids, "pids.events").as_deref(), "max"),
        cpu_usage_us,
        cpu_throttled_us,
        cpu_throttled_periods: cpu_value("nr_throttled"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(version: Version) -> Hierarchy {
        Hierarchy {
            version,
            root: "/".into(),
            leaf: "/fixture".into(),
        }
    }

    #[test]
    fn missing_fields_remain_distinct_from_measured_zero() {
        let scope = tree(Version::V2);
        let counters = read(&scope, &scope, Some(&scope), None, |path| {
            Ok(Some(
                match path.file_name().and_then(|name| name.to_str()) {
                    Some("memory.current") => "241\n",
                    Some("memory.events") => "low 0\nmax 2\noom_kill 0\n",
                    Some("cpu.stat") => "usage_usec 8192\nnr_throttled 3\nthrottled_usec 7\n",
                    _ => return Ok(None),
                }
                .into(),
            ))
        });
        assert_eq!(
            counters.ok(),
            Some(ContainerCounters {
                memory_current_bytes: 241,
                memory_peak_bytes: None,
                memory_max_events: Some(2),
                oom_kills: Some(0),
                pids_max_events: None,
                cpu_usage_us: Some(8192),
                cpu_throttled_us: Some(7),
                cpu_throttled_periods: Some(3),
            })
        );
        for malformed in ["max 0 1", "max 0\nmax 2", "max", "max -1", "prefixmax 9"] {
            assert_eq!(counter(Some(malformed), "max"), None);
        }
        assert!(read(&scope, &scope, None, None, |_| Ok(None)).is_err());
    }

    #[test]
    fn legacy_cpu_and_accounting_counters_use_nanoseconds() {
        let scope = tree(Version::V1);
        let counters = read(&scope, &scope, Some(&scope), Some(&scope), |path| {
            Ok(Some(
                match path.file_name().and_then(|name| name.to_str()) {
                    Some("memory.usage_in_bytes") => "27",
                    Some("memory.max_usage_in_bytes") => "77",
                    Some("memory.failcnt") => "0",
                    Some("pids.events") => "max 5",
                    Some("cpuacct.usage") => "98123",
                    Some("cpu.stat") => "throttled_time 18700\nnr_throttled 1",
                    _ => return Ok(None),
                }
                .into(),
            ))
        });
        assert_eq!(
            counters.ok(),
            Some(ContainerCounters {
                memory_current_bytes: 27,
                memory_peak_bytes: Some(77),
                memory_max_events: Some(0),
                oom_kills: None,
                pids_max_events: Some(5),
                cpu_usage_us: Some(98),
                cpu_throttled_us: Some(18),
                cpu_throttled_periods: Some(1),
            })
        );
    }
}
