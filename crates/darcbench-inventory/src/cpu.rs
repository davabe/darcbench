//! CPU topology, frequency and capability discovery.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{read_file, read_parse, Gap};

pub mod domains;

/// Instruction-set extensions DARCBench cares about, because each materially
/// changes the performance of a workload the suite runs.
const TRACKED_FLAGS: &[&str] = &[
    // x86-64
    "sse4_2",
    "avx",
    "avx2",
    "avx512f",
    "avx512vl",
    "aes",
    "sha_ni",
    "vaes",
    "pclmulqdq",
    "bmi2",
    "hypervisor",
    "constant_tsc",
    "tsc_reliable",
    "nonstop_tsc",
    // aarch64 (`Features` in /proc/cpuinfo)
    "asimd",
    "aes",
    "sha2",
    "sha3",
    "crc32",
    "sve",
    "sve2",
    "atomics",
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CpuInfo {
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub family: Option<String>,
    pub stepping: Option<String>,
    pub microcode: Option<String>,
    /// Worker count from available_parallelism, capped by known affinity and quota.
    pub logical_cpus: usize,
    /// Linux scheduling affinity, independent of the cgroup's CPU time budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_cpu_ids: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_cpu_count: Option<usize>,
    /// Representative logical CPU for instantaneous frequency and frequency policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_cpu: Option<usize>,
    /// CPUs contributing to aggregate /proc/stat counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc_stat_cpu_count: Option<usize>,
    /// Distinct physical cores, derived from `core_id`/`physical_package_id`
    /// and, on Arm, `cluster_id`.
    pub physical_cores: Option<usize>,
    pub sockets: Option<usize>,
    pub numa_nodes: Option<usize>,
    /// Whether the affinity set includes hardware siblings on any core.
    pub smt_enabled: Option<bool>,
    /// Nominal cpufreq base frequency when available. Earlier agents reported
    /// an instantaneous reading here.
    pub base_mhz: Option<f64>,
    pub max_mhz: Option<f64>,
    pub min_mhz: Option<f64>,
    pub governor: Option<String>,
    pub scaling_driver: Option<String>,
    /// Cache sizes in bytes, keyed by `L1d`, `L1i`, `L2`, `L3`.
    pub caches: Vec<CacheLevel>,
    pub instruction_sets: Vec<String>,
    /// True when the kernel reports any vulnerability mitigation as active;
    /// mitigations materially change syscall-heavy performance.
    pub mitigations: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheLevel {
    pub level: String,
    pub size_bytes: u64,
    /// Hardware sharers may include CPUs outside the calling thread's affinity.
    pub shared_by: Option<usize>,
}

/// Visible topology of the permitted CPU set. No individual CPU IDs or
/// claims about which CPUs the scheduler actually used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct AffinityTopology {
    pub allowed_cpus: usize,
    pub reported_cores: usize,
    pub includes_siblings: bool,
}

impl CpuInfo {
    /// Keep unknown and historical topology separate from a measured set
    /// containing a single logical CPU per core. Quotas limit time, so the
    /// worker plan can be smaller than either of the two counts.
    pub fn affinity_topology(&self) -> Option<AffinityTopology> {
        let ids = self.affinity_cpu_ids.as_ref()?;
        let allowed_cpus = self.affinity_cpu_count?;
        let reported_cores = self.physical_cores?;
        let includes_siblings = self.smt_enabled?;
        (allowed_cpus == ids.len()
            && ids.windows(2).all(|pair| pair[0] < pair[1])
            && (1..=allowed_cpus).contains(&self.logical_cpus)
            && (1..=allowed_cpus).contains(&reported_cores)
            && includes_siblings == (allowed_cpus > reported_cores))
            .then_some(AffinityTopology {
                allowed_cpus,
                reported_cores,
                includes_siblings,
            })
    }

    pub fn collect(gaps: &mut Vec<Gap>) -> Self {
        let affinity_cpu_ids = affinity();
        if affinity_cpu_ids.is_none() {
            gaps.push(Gap {
                field: "cpu.affinity_cpu_ids".into(),
                reason: "Cannot read scheduling affinity. CPU topology and clock source are unavailable.".into(),
            });
        }
        let affinity_cpu_count = affinity_cpu_ids.as_ref().map(Vec::len);
        let frequency_cpu = affinity_cpu_ids
            .as_ref()
            .and_then(|ids| ids.first().copied());
        let proc_stat_cpu_count = read_file("/proc/stat").and_then(|s| proc_stat_count(&s));
        if proc_stat_cpu_count.is_none() {
            gaps.push(Gap {
                field: "cpu.proc_stat_cpu_count".into(),
                reason: "Cannot establish how many CPUs contribute to system activity counters."
                    .into(),
            });
        }
        let cpuinfo = read_file("/proc/cpuinfo").unwrap_or_default();
        let first_block = frequency_cpu
            .and_then(|cpu| processor_block(&cpuinfo, cpu))
            .map(|block| crate::parse_kv(block, ':'))
            .unwrap_or_default();
        let field = |key: &str| -> Option<String> {
            first_block
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };

        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or_else(|_| {
                gaps.push(Gap {
                    field: "cpu.logical_cpus".into(),
                    reason:
                        "available_parallelism unavailable, using the module's one-worker fallback"
                            .into(),
                });
                1
            });

        let ids = affinity_cpu_ids.as_deref().unwrap_or_default();
        let (physical_cores, sockets) = topology(ids, |cpu| {
            let base = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
            core_key(cfg!(target_arch = "aarch64"), |file| {
                read_parse(&format!("{base}/{file}"))
            })
        });
        let numa_nodes = count_numa_nodes(ids);
        let policy = |name: &str| {
            let cpu = frequency_cpu?;
            read_file(&format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/{name}"))
                .map(|s| s.trim().to_string())
        };
        let mhz = |name: &str| {
            policy(name)?
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
                .map(|v| v as f64 / 1000.0)
        };

        let model = field("model name")
            .or_else(|| field("Model"))
            .or_else(|| field("Hardware"))
            .or_else(|| field("CPU part"));

        let instruction_sets = collect_flags(&first_block);

        Self {
            vendor: field("vendor_id").or_else(|| field("CPU implementer")),
            model,
            family: field("cpu family"),
            stepping: field("stepping"),
            microcode: field("microcode"),
            logical_cpus,
            affinity_cpu_ids,
            affinity_cpu_count,
            frequency_cpu,
            proc_stat_cpu_count,
            physical_cores,
            sockets,
            numa_nodes,
            smt_enabled: physical_cores
                .zip(affinity_cpu_count)
                .map(|(cores, allowed)| allowed > cores),
            base_mhz: mhz("base_frequency"),
            max_mhz: mhz("cpuinfo_max_freq"),
            min_mhz: mhz("cpuinfo_min_freq"),
            governor: policy("scaling_governor"),
            scaling_driver: policy("scaling_driver"),
            caches: frequency_cpu.map(collect_caches).unwrap_or_default(),
            instruction_sets,
            mitigations: collect_mitigations(),
        }
    }

    /// A representative instantaneous clock, not an average across workers.
    pub fn current_mhz() -> Option<f64> {
        let cpu = frequency_cpu()?;
        read_parse::<u64>(&scaling_cur_freq(cpu))
            .filter(|v| *v > 0)
            .map(|khz| khz as f64 / 1000.0)
            .or_else(|| cpuinfo_mhz(cpu))
    }
}

/// A finite CFS bandwidth limit. Equal CPU equivalents can hide different
/// replenishment intervals or allowances for accumulated CPU time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuBudget {
    pub quota_us: u64,
    pub period_us: u64,
    /// Absent when this kernel has no burst control for the group.
    pub burst_us: Option<u64>,
}

impl CpuBudget {
    pub fn is_valid(&self) -> bool {
        self.quota_us >= 1_000
            && (1_000..=1_000_000).contains(&self.period_us)
            && self.burst_us.is_none_or(|v| v <= self.quota_us)
    }

    pub(crate) fn tightest(budgets: &[Self]) -> Option<f64> {
        budgets
            .iter()
            .map(|q| q.quota_us as f64 / q.period_us as f64)
            .reduce(f64::min)
    }
}

/// An absent controller or a readable unlimited quota is different from
/// a CPU time budget the agent could not establish.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CpuQuota {
    Unresolved,
    NoVisibleLimit,
    Limited(f64),
}

impl CpuQuota {
    pub fn from_inventory(inventory: &crate::Inventory) -> Self {
        if inventory
            .gaps
            .iter()
            .any(|g| g.field == crate::platform::CPU_LIMIT_FIELD)
        {
            Self::Unresolved
        } else {
            inventory
                .platform
                .cgroup_cpu_limit
                .map_or(Self::NoVisibleLimit, Self::Limited)
        }
    }

    pub(crate) fn from_budgets(budgets: Option<&[CpuBudget]>) -> Self {
        let Some(budgets) = budgets else {
            return Self::Unresolved;
        };
        CpuBudget::tightest(budgets).map_or(Self::NoVisibleLimit, Self::Limited)
    }
}

/// Inputs to a fixed worker plan that an administrator can change at runtime.
/// A cpuset can change physical placement without changing cardinality.
#[derive(Clone, Debug, PartialEq)]
pub struct CpuAllocation {
    pub quota: CpuQuota,
    pub budgets: Vec<CpuBudget>,
    pub affinity: Option<Vec<usize>>,
}

impl CpuAllocation {
    pub fn current() -> Self {
        Self::with_budgets(crate::cgroup::cpu_observation().0)
    }

    pub fn from_inventory(inventory: &crate::Inventory) -> Self {
        Self {
            quota: CpuQuota::from_inventory(inventory),
            budgets: inventory
                .platform
                .cgroup_cpu_budgets
                .clone()
                .unwrap_or_default(),
            affinity: inventory.cpu.affinity_cpu_ids.clone(),
        }
    }

    pub(crate) fn with_budgets(budgets: Option<Vec<CpuBudget>>) -> Self {
        Self {
            quota: CpuQuota::from_budgets(budgets.as_deref()),
            budgets: budgets.unwrap_or_default(),
            affinity: affinity(),
        }
    }
}

fn affinity() -> Option<Vec<usize>> {
    crate::readings::text::<4096, _>("/proc/thread-self/status", |s| {
        affinity_from_status(Some(s))
    })
    .ok()
    .flatten()
}

pub(crate) fn frequency_cpu() -> Option<usize> {
    affinity()?.first().copied()
}

pub(crate) fn scaling_cur_freq(cpu: usize) -> String {
    format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq")
}

fn affinity_from_status(status: Option<&str>) -> Option<Vec<usize>> {
    let list = status?
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))?;
    cpu_ids(list)
}

/// Parse the kernel's ascending ranges. Reject a partial or overlapping list
/// instead of guessing which CPUs it meant.
pub(crate) fn cpu_ids(list: &str) -> Option<Vec<usize>> {
    cpu_ids_bounded(list, 1 << 20)
}

fn cpu_ids_bounded(list: &str, limit: usize) -> Option<Vec<usize>> {
    let mut ids = Vec::new();
    for range in list.trim().split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        let first: u32 = first.parse().ok()?;
        let last: u32 = last.parse().ok()?;
        if first > last
            || ids
                .last()
                .is_some_and(|previous| *previous >= first as usize)
        {
            return None;
        }
        // Bound expansion if a malformed mount supplies a huge range.
        if u64::from(last) - u64::from(first) + 1 + ids.len() as u64 > limit as u64 {
            return None;
        }
        ids.extend((first..=last).map(|cpu| cpu as usize));
    }
    Some(ids)
}

pub(crate) fn proc_stat_count(stat: &str) -> Option<usize> {
    let count = stat
        .lines()
        .filter_map(|line| line.split_whitespace().next()?.strip_prefix("cpu"))
        .filter(|suffix| !suffix.is_empty() && suffix.bytes().all(|ch| ch.is_ascii_digit()))
        .count();
    (count > 0).then_some(count)
}

fn processor_block(cpuinfo: &str, cpu: usize) -> Option<&str> {
    cpuinfo.split("\n\n").find(|block| {
        block.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, id)| {
                name.trim() == "processor" && id.trim().parse() == Ok(cpu)
            })
        })
    })
}

pub(crate) fn cpuinfo_mhz(cpu: usize) -> Option<f64> {
    // The kernel generates cpuinfo on demand. One bounded read normally
    // supplies the first CPU block. Only use it for CPU 0, with the original
    // whole-file fallback on a short or undecodable prefix.
    if cpu == 0 {
        let mut prefix = [0; 4096];
        if let Some(mhz) = std::fs::File::open("/proc/cpuinfo")
            .ok()
            .and_then(|mut f| std::io::Read::read(&mut f, &mut prefix).ok())
            .and_then(|n| std::str::from_utf8(&prefix[..n]).ok())
            .and_then(|data| prefix_mhz(data, cpu))
        {
            return Some(mhz);
        }
    }
    parse_cpuinfo_mhz(&read_file("/proc/cpuinfo")?, cpu)
}

/// A read of procfs can end anywhere, including inside the number.
/// Parse only terminated lines and let the caller retry with the full file.
fn prefix_mhz(input: &str, cpu: usize) -> Option<f64> {
    let (complete, _) = input.rsplit_once('\n')?;
    parse_cpuinfo_mhz(complete, cpu)
}

fn parse_cpuinfo_mhz(cpuinfo: &str, cpu: usize) -> Option<f64> {
    processor_block(cpuinfo, cpu)?
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "cpu MHz").then_some(value.trim())
        })?
        .parse::<f64>()
        .ok()
        .filter(|mhz| mhz.is_finite() && *mhz > 0.0)
}

/// Package, cluster and core number of a CPU. Linux restarts `core_id` in each
/// cluster on Arm systems described by a device tree. On x86 it is unique in
/// the package and a cluster is only a group sharing L2, so leave it out.
fn core_key(
    clustered: bool,
    read: impl Fn(&str) -> Option<i64>,
) -> Option<(i64, Option<i64>, i64)> {
    let id = |file| read(file).filter(|id| *id >= 0);
    Some((
        id("physical_package_id")?,
        // Older kernels have no cluster file. The value -1 means unknown.
        if clustered { id("cluster_id") } else { None },
        id("core_id")?,
    ))
}

/// A partial topology cannot establish the number of physical cores or SMT.
fn topology(
    ids: &[usize],
    mut read: impl FnMut(usize) -> Option<(i64, Option<i64>, i64)>,
) -> (Option<usize>, Option<usize>) {
    let mut cores = BTreeSet::new();
    let mut packages = BTreeSet::new();
    for &cpu in ids {
        let Some(core) = read(cpu) else {
            return (None, None);
        };
        cores.insert(core);
        packages.insert(core.0);
    }
    if cores.is_empty() {
        return (None, None);
    }
    (Some(cores.len()), Some(packages.len()))
}

fn count_numa_nodes(ids: &[usize]) -> Option<usize> {
    let entries = std::fs::read_dir("/sys/devices/system/node").ok()?;
    let mut covered = BTreeSet::new();
    let mut nodes = 0;
    for entry in entries {
        let entry = entry.ok()?;
        if !entry
            .file_name()
            .to_str()?
            .strip_prefix("node")
            .is_some_and(|v| v.parse::<usize>().is_ok())
        {
            continue;
        }
        let list = std::fs::read_to_string(entry.path().join("cpulist")).ok()?;
        if list.trim().is_empty() {
            continue;
        }
        let before = covered.len();
        covered.extend(
            cpu_ids(&list)?
                .into_iter()
                .filter(|cpu| ids.binary_search(cpu).is_ok()),
        );
        nodes += usize::from(covered.len() > before);
    }
    (nodes > 0 && covered.len() == ids.len()).then_some(nodes)
}

fn collect_flags(block: &[(String, String)]) -> Vec<String> {
    let raw = block
        .iter()
        .find(|(k, _)| k == "flags" || k == "Features")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let present: BTreeSet<&str> = raw.split_whitespace().collect();
    TRACKED_FLAGS
        .iter()
        .filter(|f| present.contains(**f))
        .map(|f| f.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn collect_caches(cpu: usize) -> Vec<CacheLevel> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for index in 0..8u32 {
        let base = format!("/sys/devices/system/cpu/cpu{cpu}/cache/index{index}");
        let Some(level) = read_file(&format!("{base}/level")).map(|s| s.trim().to_string()) else {
            continue;
        };
        let kind = read_file(&format!("{base}/type"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let Some(size) = read_file(&format!("{base}/size")) else {
            continue;
        };
        let Some(bytes) = parse_size_kib(size.trim()) else {
            continue;
        };

        let label = match (level.as_str(), kind.as_str()) {
            ("1", "Data") => "L1d".to_string(),
            ("1", "Instruction") => "L1i".to_string(),
            (l, _) => format!("L{l}"),
        };
        if !seen.insert(label.clone()) {
            continue;
        }
        let shared_by = read_file(&format!("{base}/shared_cpu_list"))
            .and_then(|s| cpu_ids(&s))
            .map(|ids| ids.len());
        out.push(CacheLevel {
            level: label,
            size_bytes: bytes,
            shared_by,
        });
    }
    out
}

/// Parses sysfs cache sizes like `32K`, `1280K`, `32768K`, `16M`.
fn parse_size_kib(s: &str) -> Option<u64> {
    let (digits, suffix) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let value: u64 = digits.parse().ok()?;
    let scale = match suffix {
        "K" | "KiB" | "k" => 1024,
        "M" | "MiB" | "m" => 1024 * 1024,
        "G" | "GiB" | "g" => 1024 * 1024 * 1024,
        "B" => 1,
        _ => return None,
    };
    value.checked_mul(scale).filter(|bytes| *bytes > 0)
}

fn collect_mitigations() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu/vulnerabilities") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let value = std::fs::read_to_string(entry.path()).ok()?;
            let value = value.trim();
            (!value.starts_with("Not affected")).then(|| format!("{name}: {value}"))
        })
        .collect()
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn cpu_collects_a_plausible_topology() {
        let mut gaps = Vec::new();
        let cpu = CpuInfo::collect(&mut gaps);
        assert!(cpu.logical_cpus >= 1);
        if let Some(cores) = cpu.physical_cores {
            assert!(
                cores <= cpu.affinity_cpu_count.expect("affinity"),
                "physical cores cannot exceed the number of CPUs in the affinity set"
            );
            assert!(cores >= 1);
        }
    }

    #[test]
    fn affinity_topology_separates_reported_cores_from_the_worker_budget() {
        let mut cpu = CpuInfo::collect(&mut Vec::new());
        cpu.logical_cpus = 1;
        cpu.affinity_cpu_ids = Some(vec![1, 3, 9, 11]);
        cpu.affinity_cpu_count = Some(4);
        cpu.physical_cores = Some(2);
        cpu.smt_enabled = Some(true);
        let full = cpu.affinity_topology().unwrap();
        assert_eq!(
            (
                full.allowed_cpus,
                full.reported_cores,
                full.includes_siblings
            ),
            (4, 2, true)
        );
        cpu.logical_cpus = 4;
        assert_eq!(cpu.affinity_topology(), Some(full));
        cpu.physical_cores = Some(4);
        assert!(cpu.affinity_topology().is_none());
        cpu.smt_enabled = Some(false);
        assert!(!cpu.affinity_topology().unwrap().includes_siblings);
        for bad in [None, Some(0), Some(5)] {
            cpu.physical_cores = bad;
            assert!(cpu.affinity_topology().is_none());
        }
        cpu.physical_cores = Some(4);
        for bad in [
            None,
            Some(vec![1, 3]),
            Some(vec![3, 3, 9, 11]),
            Some(vec![3, 1, 9, 11]),
        ] {
            cpu.affinity_cpu_ids = bad;
            assert!(cpu.affinity_topology().is_none());
        }
    }

    #[test]
    fn sparse_affinity_and_quota_are_independent() {
        let ids = affinity_from_status(Some("Cpus_allowed_list:\t8-9,24,40\n")).unwrap();
        assert_eq!(ids, [8, 9, 24, 40]);
        let observed = topology(&ids, |cpu| match cpu {
            8 | 24 => Some((0, None, 4)),
            9 => Some((0, None, 5)),
            40 => Some((1, None, 4)),
            _ => None,
        });
        assert_eq!(observed, (Some(3), Some(2)));
        assert_eq!(
            proc_stat_count("cpu 1\ncpu0 1\ncpu3 1\ncpu42 2\ncpuMHz 1\n"),
            Some(3)
        );
        assert_eq!(proc_stat_count("cpu 1\n"), None);
    }

    #[test]
    fn core_numbers_that_restart_in_each_cluster_are_distinct_only_on_arm() {
        // Eight single-threaded cores in clusters of four, two and two.
        let ids: Vec<usize> = (0..8).collect();
        let place = [
            (0, 0),
            (0, 1),
            (0, 2),
            (0, 3),
            (1, 0),
            (1, 1),
            (2, 0),
            (2, 1),
        ];
        let observe = |clustered, known: bool| {
            topology(&ids, |cpu| {
                core_key(clustered, |file| match file {
                    "physical_package_id" => Some(0),
                    "cluster_id" if known => Some(place[cpu].0),
                    "cluster_id" => Some(-1),
                    _ => Some(place[cpu].1),
                })
            })
        };
        assert_eq!(observe(true, true), (Some(8), Some(1)));
        // Without cluster numbers the result stays what it was before.
        assert_eq!(observe(true, false), (Some(4), Some(1)));
        // An x86 cluster file must not change any count.
        assert_eq!(observe(false, true), (Some(4), Some(1)));
        // A negative package number is still an unresolved topology.
        assert_eq!(core_key(true, |_| Some(-1)), None);
    }

    #[test]
    fn an_unreadable_or_partial_topology_does_not_claim_smt() {
        assert!(affinity_from_status(None).is_none());
        assert!(affinity_from_status(Some("Name:\ttest\n")).is_none());
        for invalid in ["", "9-8", "0-4,4", "3,bad", "0-4294967295"] {
            assert!(cpu_ids(invalid).is_none());
        }
        assert_eq!(
            topology(&[8, 24], |cpu| (cpu == 8).then_some((0, None, 4))),
            (None, None)
        );
        assert_eq!(topology(&[], |_| None), (None, None));
    }

    #[test]
    fn a_short_cpuinfo_read_cannot_report_only_the_leading_digits() {
        let input = "processor : 0\ncpu MHz : 2399.807\nmodel name : example\n";
        let complete = input.find("model name").unwrap();
        for end in 0..=input.len() {
            let expected = (end >= complete).then_some(2399.807);
            assert_eq!(prefix_mhz(&input[..end], 0), expected, "end {end}");
        }
        let reordered = "cpu MHz : 1200\nprocessor : 0";
        assert_eq!(prefix_mhz(reordered, 0), None);
        assert_eq!(prefix_mhz(&format!("{reordered}\n"), 0), Some(1200.));
        assert_eq!(prefix_mhz(input, 1), None);
        // Only a bounded prefix needs the terminator. At EOF the last
        // complete value can legitimately be missing a newline.
        assert_eq!(parse_cpuinfo_mhz(&input[..complete - 1], 0), Some(2399.807));
    }

    #[test]
    fn frequency_follows_the_selected_processor() {
        let data = "processor : 0\ncpu MHz : 3300\n\nprocessor : 17\ncpu MHz : 1550\n";
        assert_eq!(parse_cpuinfo_mhz(data, 17), Some(1550.0));
        assert!(parse_cpuinfo_mhz(data, 8).is_none());
        assert!(
            parse_cpuinfo_mhz("processor : 17\n\nprocessor : 24\ncpu MHz : 800\n", 17).is_none()
        );
        assert!(scaling_cur_freq(17).contains("/cpu17/"));
    }

    #[test]
    fn cache_size_parsing() {
        assert_eq!(parse_size_kib("32K"), Some(32 * 1024));
        assert_eq!(parse_size_kib("1280K"), Some(1280 * 1024));
        assert_eq!(parse_size_kib("16M"), Some(16 * 1024 * 1024));
        assert_eq!(parse_size_kib("garbage"), None);
        assert_eq!(parse_size_kib("32unknown"), None);
        assert_eq!(parse_size_kib("18446744073709551615K"), None);
        assert_eq!(parse_size_kib("0M"), None);
    }

    #[test]
    fn cpu_list_counting() {
        assert_eq!(cpu_ids("0-3").unwrap().len(), 4);
        assert_eq!(cpu_ids("0-3,8,10-11").unwrap().len(), 7);
        assert_eq!(cpu_ids("0").unwrap().len(), 1);
        assert!(cpu_ids("0-3,invalid").is_none());
    }

    #[test]
    fn only_tracked_flags_are_reported() {
        let block = vec![(
            "flags".to_string(),
            "fpu vme avx2 aes some_unknown_flag sha_ni".to_string(),
        )];
        let flags = collect_flags(&block);
        assert!(flags.contains(&"avx2".to_string()));
        assert!(flags.contains(&"aes".to_string()));
        assert!(!flags.contains(&"some_unknown_flag".to_string()));
        assert!(!flags.contains(&"fpu".to_string()));
    }
}
