//! Memory capacity, swap and pressure.

use serde::{Deserialize, Serialize};

use crate::{parse_kv, platform::PresenceTracked, read_file, Gap, Inventory};

fn kib_bytes(value: &str) -> Option<u64> {
    let mut fields = value.split_whitespace();
    let kib = fields.next()?.parse::<u64>().ok()?;
    if fields.next()? != "kB" || fields.next().is_some() {
        return None;
    }
    kib.checked_mul(1024)
}

pub(crate) fn checked_headroom(total: u64, available: u64) -> u64 {
    if available <= total {
        available
    } else {
        0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryInfo {
    pub total_bytes: u64,
    /// `MemAvailable`, the only field that actually predicts what a new
    /// allocation can get. `MemFree` is famously misleading on a warm host.
    pub available_bytes: u64,
    pub free_bytes: u64,
    pub buffers_bytes: u64,
    pub cached_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
    pub hugepages_total: u64,
    /// `vm.swappiness`, which changes how a memory benchmark behaves.
    pub swappiness: Option<u32>,
    /// True when the host exposes PSI, enabling real memory-pressure detection.
    pub psi_available: bool,
}

impl MemoryInfo {
    pub fn collect(gaps: &mut Vec<Gap>) -> Self {
        let raw = read_file("/proc/meminfo").unwrap_or_else(|| {
            gaps.push(Gap {
                field: "memory".into(),
                reason: "/proc/meminfo unreadable".into(),
            });
            String::new()
        });
        let fields = parse_kv(&raw, ':');
        let usage = MemoryUsage::parse(&raw);
        if !usage.memory_observed && !gaps.iter().any(|g| g.field == "memory") {
            gaps.push(Gap {
                field: "memory.available_bytes".into(),
                reason: "missing or inconsistent MemTotal and MemAvailable pair".into(),
            });
        }
        let get = |key: &str| -> u64 {
            fields
                .iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| kib_bytes(v))
                .unwrap_or(0)
        };
        let count = |key: &str| -> u64 {
            fields
                .iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| v.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0)
        };

        Self {
            total_bytes: usage.total_bytes,
            available_bytes: usage.available_bytes,
            free_bytes: get("MemFree"),
            buffers_bytes: get("Buffers"),
            cached_bytes: get("Cached"),
            swap_total_bytes: get("SwapTotal"),
            swap_free_bytes: get("SwapFree"),
            hugepages_total: count("HugePages_Total"),
            swappiness: crate::read_parse("/proc/sys/vm/swappiness"),
            psi_available: std::path::Path::new("/proc/pressure/memory").exists(),
        }
    }

    /// Reject an impossible host estimate for allocations while preserving
    /// the reported fields for diagnostics and signed evidence.
    pub fn checked_available_bytes(&self) -> u64 {
        checked_headroom(self.total_bytes, self.available_bytes)
    }

    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    pub fn swap_used_bytes(&self) -> u64 {
        self.swap_total_bytes.saturating_sub(self.swap_free_bytes)
    }
}

/// A point-in-time explanation of the memory bound before workload and
/// evidence reserves. Keep it separate from the signed inventory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct MemoryCapacity {
    pub visible_total_bytes: Option<u64>,
    pub cgroup_status: CgroupStatus,
    pub cgroup_limit_bytes: Option<u64>,
    pub cgroup_remaining_bytes: Option<u64>,
    pub headroom_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CgroupStatus {
    Limited,
    NoVisibleLimit,
    Unresolved,
    NotRecorded,
}

impl Inventory {
    pub fn memory_capacity(&self) -> MemoryCapacity {
        use CgroupStatus::*;
        let p = &self.platform;
        let limit = p.cgroup_mem_limit_bytes;
        let remaining = p.cgroup_mem_available_bytes.value();
        let group_gap = self
            .gaps
            .iter()
            .any(|g| g.field == "platform.cgroup_mem_available_bytes");
        let status = match (limit, &p.cgroup_mem_available_bytes) {
            _ if p.cgroup_mem_unresolved => Unresolved,
            (Some(cap), PresenceTracked::Present(Some(n))) if *n > cap => Unresolved,
            (Some(_), _) => Limited,
            (None, PresenceTracked::Present(Some(_))) => Unresolved,
            (None, _) if group_gap => Unresolved,
            (None, PresenceTracked::Missing) => NotRecorded,
            (None, PresenceTracked::Present(None)) => NoVisibleLimit,
        };
        let visible = (self.memory.total_bytes > 0).then_some(self.memory.total_bytes);
        let host_known = visible.is_some()
            && self.memory.available_bytes <= self.memory.total_bytes
            && !self
                .gaps
                .iter()
                .any(|g| matches!(g.field.as_str(), "memory" | "memory.available_bytes"));
        let usage = (status == Limited && !group_gap)
            .then_some(remaining)
            .flatten();
        let known = host_known && (status == NoVisibleLimit || usage.is_some());
        MemoryCapacity {
            visible_total_bytes: visible,
            cgroup_status: status,
            cgroup_limit_bytes: (status == Limited).then_some(limit).flatten(),
            cgroup_remaining_bytes: usage,
            headroom_bytes: known
                .then(|| p.effective_available_memory(self.memory.checked_available_bytes())),
        }
    }
}

impl MemoryCapacity {
    /// Shared labels for the local CLI and the offline HTML report.
    pub fn labels(&self) -> [(&'static str, String); 3] {
        let amount = |n: Option<u64>| n.map(format_bytes).unwrap_or_else(|| "unavailable".into());
        let limit = match self.cgroup_status {
            CgroupStatus::Limited => amount(self.cgroup_limit_bytes),
            CgroupStatus::NoVisibleLimit => "no visible limit".into(),
            CgroupStatus::Unresolved => "unresolved".into(),
            CgroupStatus::NotRecorded => "not recorded".into(),
        };
        [
            ("visible RAM", amount(self.visible_total_bytes)),
            ("cgroup RAM cap", limit),
            ("RAM headroom", amount(self.headroom_bytes)),
        ]
    }
}

pub fn format_bytes(bytes: u64) -> String {
    for (label, scale) in [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
        if bytes >= scale {
            return format!("{:.1} {label}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} bytes")
}

/// Just the memory fields telemetry reports, parsed without allocating.
///
/// [`MemoryInfo::collect`] turns every `/proc/meminfo` key into two owned
/// strings and reads two further files. Doing that once a second, for the four
/// numbers a telemetry snapshot actually carries, was the bulk of the sampler's
/// allocation traffic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
    /// A complete, unambiguous pair with a positive total and usable units.
    pub memory_observed: bool,
    /// A machine with no swap can legitimately report two zeroes.
    pub swap_observed: bool,
}

impl MemoryUsage {
    /// Parses the fields of interest out of `/proc/meminfo` contents.
    pub fn parse(meminfo: &str) -> Self {
        let mut fields = [None; 4];
        let mut seen = [false; 4];
        for line in meminfo.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let i = match key {
                "MemTotal" => 0,
                "MemAvailable" => 1,
                "SwapTotal" => 2,
                "SwapFree" => 3,
                _ => continue,
            };
            // A duplicate cannot repair a malformed or inconsistent first
            // reading. Also leave zero headroom for the allocation guard.
            fields[i] = if seen[i] { None } else { kib_bytes(value) };
            seen[i] = true;
        }
        let [total, available, swap, free] = fields;
        Self {
            total_bytes: total.unwrap_or(0),
            available_bytes: available.unwrap_or(0),
            swap_total_bytes: swap.unwrap_or(0),
            swap_free_bytes: free.unwrap_or(0),
            memory_observed: matches!((total, available), (Some(t), Some(a)) if t > 0 && a <= t),
            swap_observed: matches!((swap, free), (Some(t), Some(f)) if f <= t),
        }
    }

    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    pub fn swap_used_bytes(&self) -> u64 {
        self.swap_total_bytes.saturating_sub(self.swap_free_bytes)
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn memory_collects_sane_values() {
        let mut gaps = Vec::new();
        let m = MemoryInfo::collect(&mut gaps);
        assert!(m.total_bytes > 0, "gaps: {gaps:?}");
        assert!(m.available_bytes <= m.total_bytes);
        assert!(m.used_bytes() <= m.total_bytes);
    }

    #[test]
    fn usage_parsing_matches_the_full_collector() {
        let raw = read_file("/proc/meminfo").expect("/proc/meminfo");
        let usage = MemoryUsage::parse(&raw);
        let full = MemoryInfo::collect(&mut Vec::new());

        // The cheap per-sample path must agree with the full collector on
        // every field it claims to provide; a faster wrong number is worse
        // than a slow right one.
        assert_eq!(usage.total_bytes, full.total_bytes);
        assert_eq!(usage.swap_total_bytes, full.swap_total_bytes);
        assert!(usage.total_bytes > 0);
    }

    #[test]
    fn usage_parsing_ignores_junk_and_reports_kib_as_bytes() {
        let usage = MemoryUsage::parse(
            "MemTotal:       16266152 kB\n\
             MemAvailable:    8000000 kB\n\
             not a key value line\n\
             SwapTotal:        102396 kB\n\
             SwapFree:          102396 kB\n\
             Cached:          1234 kB\n",
        );
        assert_eq!(usage.total_bytes, 16_266_152 * 1024);
        assert_eq!(usage.available_bytes, 8_000_000 * 1024);
        assert_eq!(usage.used_bytes(), (16_266_152 - 8_000_000) * 1024);
        assert_eq!(usage.swap_used_bytes(), 0);
    }

    #[test]
    fn observed_headroom_is_bounded_and_unknown_limits_stay_unknown() {
        let mut inv = Inventory::collect();
        inv.gaps.clear();
        inv.memory.total_bytes = 8 << 30;
        inv.memory.available_bytes = 128 << 20;
        inv.platform.cgroup_mem_unresolved = false;
        inv.platform.cgroup_mem_limit_bytes = None;
        inv.platform.cgroup_mem_available_bytes = PresenceTracked::Missing;
        assert_eq!(
            inv.memory_capacity().cgroup_status,
            CgroupStatus::NotRecorded
        );
        assert_eq!(inv.memory_capacity().headroom_bytes, None);
        inv.platform.cgroup_mem_available_bytes = None.into();
        assert_eq!(
            inv.memory_capacity().cgroup_status,
            CgroupStatus::NoVisibleLimit
        );
        assert_eq!(inv.memory_capacity().headroom_bytes, Some(128 << 20));
        inv.platform.cgroup_mem_limit_bytes = Some(256 << 20);
        assert_eq!(inv.memory_capacity().cgroup_status, CgroupStatus::Limited);
        assert_eq!(inv.memory_capacity().headroom_bytes, None);
        for bytes in [0, 4096, 256 << 20] {
            inv.platform.cgroup_mem_available_bytes = Some(bytes).into();
            let capacity = inv.memory_capacity();
            assert_eq!(capacity.cgroup_remaining_bytes, Some(bytes));
            assert_eq!(capacity.headroom_bytes, Some(bytes.min(128 << 20)));
        }
        inv.platform.cgroup_mem_available_bytes = Some(257 << 20).into();
        assert_eq!(
            inv.memory_capacity().cgroup_status,
            CgroupStatus::Unresolved
        );
        assert_eq!(inv.memory_capacity().headroom_bytes, None);
        inv.platform.cgroup_mem_available_bytes = Some(256 << 20).into();
        inv.platform.cgroup_mem_unresolved = true;
        assert_eq!(inv.memory_capacity().headroom_bytes, None);
        inv.platform.cgroup_mem_unresolved = false;
        inv.gaps.push(Gap {
            field: "memory.available_bytes".into(),
            reason: "fixture".into(),
        });
        assert_eq!(inv.memory_capacity().headroom_bytes, None);
    }

    #[test]
    fn memory_and_swap_have_independent_observation_pairs() {
        let valid = "MemTotal: 128 kB\nMemAvailable: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB";
        let observed = MemoryUsage::parse(valid);
        assert!(observed.memory_observed && observed.swap_observed);
        assert_eq!(observed.used_bytes(), 128 * 1024);
        assert_eq!(observed.swap_used_bytes(), 0);
        for value in ["", "0 MB", "129 kB", "12 kB\nMemAvailable: 8 kB"] {
            let parsed = MemoryUsage::parse(
                &valid.replace("MemAvailable: 0 kB", &format!("MemAvailable: {value}")),
            );
            assert!(!parsed.memory_observed && parsed.swap_observed);
            assert_eq!(
                checked_headroom(parsed.total_bytes, parsed.available_bytes),
                0
            );
        }
        for value in ["", "0", "1 kB", "0 kB\nSwapFree: 0 kB"] {
            let parsed =
                MemoryUsage::parse(&valid.replace("SwapFree: 0 kB", &format!("SwapFree: {value}")));
            assert!(parsed.memory_observed && !parsed.swap_observed);
        }
        assert!(!MemoryUsage::parse("MemTotal: 0 kB\nMemAvailable: 0 kB").memory_observed);
    }

    #[test]
    fn allocations_require_consistent_host_bytes() {
        for value in ["1 MB", "1024", "1 kB extra", "18014398509481984 kB"] {
            let usage = MemoryUsage::parse(&format!("MemTotal: 1 kB\nMemAvailable: {value}\n"));
            assert_eq!(usage.available_bytes, 0);
        }
        assert_eq!(checked_headroom(0, 1), 0);
        assert_eq!(checked_headroom(1024, 1025), 0);
        assert_eq!(checked_headroom(1024, 1024), 1024);
    }

    #[test]
    fn usage_parsing_of_an_empty_file_yields_zeroes_not_a_panic() {
        assert_eq!(MemoryUsage::parse(""), MemoryUsage::default());
    }

    #[test]
    fn swap_used_never_underflows() {
        let m = MemoryInfo {
            total_bytes: 1,
            available_bytes: 0,
            free_bytes: 0,
            buffers_bytes: 0,
            cached_bytes: 0,
            swap_total_bytes: 0,
            // Deliberately inconsistent input, as can happen when the two
            // fields are read a moment apart.
            swap_free_bytes: 500,
            hugepages_total: 0,
            swappiness: None,
            psi_available: false,
        };
        assert_eq!(m.swap_used_bytes(), 0);
    }
}
