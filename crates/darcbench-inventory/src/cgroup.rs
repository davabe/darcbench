//! Linux cgroup controllers as seen from this process's mount namespace.
//!
//! A controller may be mounted below a subtree, at an arbitrary path, or
//! alongside another controller on v1. Resolve membership before reading
//! limits. Only visible ancestors contribute. No paths enter the inventory.

use std::io::{self, BufRead};
use std::path::{Component, Path, PathBuf};

use crate::cpu::CpuBudget;

pub(crate) mod sandbox;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Version {
    V1,
    V2,
}

#[derive(Debug)]
struct Mount {
    version: Version,
    root: PathBuf,
    target: PathBuf,
    options: String,
}

/// Mountinfo uses octal escapes even though cgroup membership uses literal
/// spaces. Decode once so a literal backslash followed by digits stays literal.
fn mount_path(field: &str) -> Option<PathBuf> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut input = field.bytes();
    while let Some(b) = input.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        let value = match [input.next()?, input.next()?, input.next()?] {
            [b'0', b'4', b'0'] => b' ',
            [b'0', b'1', b'1'] => b'\t',
            [b'0', b'1', b'2'] => b'\n',
            [b'1', b'3', b'4'] => b'\\',
            _ => return None,
        };
        bytes.push(value);
    }
    let path = PathBuf::from(String::from_utf8(bytes).ok()?);
    valid_path(&path).then_some(path)
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

fn mount(line: &str) -> Option<Mount> {
    let (fields, fs) = line.split_once(" - ")?;
    let mut fs = fs.split_ascii_whitespace();
    let version = match fs.next()? {
        "cgroup" => Version::V1,
        "cgroup2" => Version::V2,
        _ => return None,
    };
    let mut fields = fields.split_ascii_whitespace();
    Some(Mount {
        version,
        root: mount_path(fields.nth(3)?)?,
        target: mount_path(fields.next()?)?,
        options: fs.nth(1)?.to_string(),
    })
}

#[derive(Debug)]
struct Layout {
    membership: String,
    mounts: Vec<Mount>,
}

#[derive(Debug)]
struct Hierarchy {
    version: Version,
    root: PathBuf,
    leaf: PathBuf,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unresolved cgroup controller")
}

impl Layout {
    fn current() -> io::Result<Self> {
        // A threaded hierarchy can place the workload coordinator and the
        // process leader under different CPU controllers.
        Self::for_membership(std::fs::read_to_string("/proc/thread-self/cgroup")?)
    }

    // Even for a service in a separate mount namespace, resolve the
    // membership against our mounts. Never follow paths through its root.
    fn for_membership(membership: String) -> io::Result<Self> {
        let file = std::fs::File::open("/proc/self/mountinfo")?;
        let mut reader = io::BufReader::new(file);
        let mut buf = Vec::new();
        let mut mounts = Vec::new();
        while reader.read_until(b'\n', &mut buf)? != 0 {
            if let Some(m) = std::str::from_utf8(&buf).ok().and_then(mount) {
                mounts.push(m);
            }
            buf.clear();
        }
        Ok(Self { membership, mounts })
    }

    /// `check` confirms that a candidate is what its mount entry claims.
    fn select(
        &self,
        controller: &str,
        check: impl Fn(&Hierarchy) -> io::Result<()>,
    ) -> io::Result<Option<Hierarchy>> {
        let mut unified = None;
        let mut legacy = None;
        for entry in self.membership.lines() {
            let mut fields = entry.splitn(3, ':');
            let id = fields.next().ok_or_else(invalid)?;
            let names = fields.next().ok_or_else(invalid)?;
            let path = Path::new(fields.next().ok_or_else(invalid)?);
            if names.split(',').any(|c| c == controller) {
                legacy = Some(path);
            } else if id == "0" && names.is_empty() {
                unified = Some(path);
            }
        }
        // On hybrid systems each controller belongs to a single hierarchy.
        let (version, group) = match (legacy, unified) {
            (Some(path), _) => (Version::V1, path),
            (None, Some(path)) => (Version::V2, path),
            (None, None) => return Ok(None),
        };
        if !valid_path(group) {
            return Err(invalid());
        }
        let candidates: Vec<_> = self
            .mounts
            .iter()
            .filter(|m| {
                m.version == version
                    && (version == Version::V2 || m.options.split(',').any(|c| c == controller))
            })
            .filter_map(|m| Some((m, group.strip_prefix(&m.root).ok()?)))
            .map(|(m, tail)| (m, tail, tail.components().count()))
            .collect();
        // Prefer the mount exposing the largest set of ancestors. Another
        // mount can expose the same set when something covers one of them. A
        // smaller set would silently drop the limits of the ancestors it hides.
        let depth = candidates.iter().map(|(_, _, depth)| *depth).max();
        let mut failure = invalid();
        for (m, tail, _) in candidates.iter().rev().filter(|c| Some(c.2) == depth) {
            let tree = Hierarchy {
                version,
                root: m.target.clone(),
                leaf: m.target.join(tail),
            };
            match check(&tree) {
                Ok(()) => return Ok(Some(tree)),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }

    fn visible(&self, controller: &str) -> io::Result<Option<Hierarchy>> {
        self.select(controller, |tree| {
            // An overmount or a process migration must not make a missing
            // controller file look like a confirmed unlimited controller.
            let magic = match tree.version {
                Version::V1 => 0x27e0eb,
                Version::V2 => 0x63677270,
            };
            if rustix::fs::statfs(&tree.leaf)?.f_type as u32 != magic {
                return Err(invalid());
            }
            Ok(())
        })
    }
}

impl Hierarchy {
    fn directories(&self) -> impl Iterator<Item = &Path> {
        self.leaf
            .ancestors()
            .take_while(|path| path.starts_with(&self.root))
    }
}

/// A missing controller file on v2 is normal at the hierarchy root and
/// when a parent has not enabled delegation. Propagate all other errors.
fn control(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn number(value: &str) -> io::Result<u64> {
    value.trim().parse().map_err(|_| invalid())
}

fn finite_budget(quota: &str, period: &str, unlimited: &str) -> io::Result<Option<CpuBudget>> {
    let period = number(period)?;
    if !(1_000..=1_000_000).contains(&period) {
        return Err(invalid());
    }
    if quota.trim() == unlimited {
        return Ok(None);
    }
    Ok(Some(CpuBudget {
        quota_us: number(quota)?,
        period_us: period,
        burst_us: None,
    }))
}

fn cpu_bounds(
    tree: &Hierarchy,
    read: impl Fn(&Path) -> io::Result<Option<String>>,
) -> io::Result<Vec<CpuBudget>> {
    let mut budgets = Vec::new();
    for dir in tree.directories() {
        let cap = match tree.version {
            Version::V1 => {
                let quota = read(&dir.join("cpu.cfs_quota_us"))?.ok_or_else(invalid)?;
                let period = read(&dir.join("cpu.cfs_period_us"))?.ok_or_else(invalid)?;
                finite_budget(&quota, &period, "-1")?
            }
            Version::V2 => {
                let Some(max) = read(&dir.join("cpu.max"))? else {
                    continue;
                };
                let mut parts = max.split_whitespace();
                let quota = parts.next().ok_or_else(invalid)?;
                let period = parts.next().ok_or_else(invalid)?;
                if parts.next().is_some() {
                    return Err(invalid());
                }
                finite_budget(quota, period, "max")?
            }
        };
        if let Some(mut budget) = cap {
            let burst = match tree.version {
                Version::V1 => "cpu.cfs_burst_us",
                Version::V2 => "cpu.max.burst",
            };
            budget.burst_us = read(&dir.join(burst))?.as_deref().map(number).transpose()?;
            if !budget.is_valid() {
                return Err(invalid());
            }
            budgets.push(budget);
        }
    }
    Ok(budgets)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Memory {
    pub(crate) limit: Option<u64>,
    pub(crate) remaining: Option<u64>,
}

fn memory_bounds(
    tree: &Hierarchy,
    read: impl Fn(&Path) -> io::Result<Option<String>>,
) -> io::Result<Memory> {
    // The kernel reclaims from and throttles a v2 group above memory.high. A
    // workload sized past it would measure that pressure, or be stopped by a
    // userspace OOM daemon, long before it reached memory.max.
    let (max_names, usage_name): (&[&str], _) = match tree.version {
        Version::V1 => (&["memory.limit_in_bytes"], "memory.usage_in_bytes"),
        Version::V2 => (&["memory.max", "memory.high"], "memory.current"),
    };
    let mut limit: Option<u64> = None;
    let mut available = Some(u64::MAX);
    for dir in tree.directories() {
        let mut tightest: Option<u64> = None;
        for name in max_names {
            let raw = read(&dir.join(name))?;
            let bound = match (tree.version, raw.as_deref().map(str::trim)) {
                (Version::V2, None | Some("max")) => continue,
                (Version::V1, None) => return Err(invalid()),
                (_, Some(raw)) => number(raw)?,
            };
            // v1's unlimited value is LONG_MAX rounded down to a page on
            // 64-bit Linux. A real zero limit must constrain the process.
            if tree.version == Version::V1 && bound >= (1u64 << 62) {
                continue;
            }
            tightest = Some(tightest.map_or(bound, |old| old.min(bound)));
        }
        let Some(maximum) = tightest else {
            continue;
        };
        let current = read(&dir.join(usage_name))
            .ok()
            .flatten()
            .and_then(|s| number(&s).ok());
        limit = Some(limit.map_or(maximum, |old| old.min(maximum)));
        // Each ancestor can have a different set of charged siblings.
        // Missing usage at any finite scope invalidates the whole estimate.
        available = available
            .zip(current)
            .map(|(old, used)| old.min(maximum.saturating_sub(used)));
    }
    Ok(Memory {
        limit,
        remaining: limit.and(available),
    })
}

impl Layout {
    fn memory(&self) -> io::Result<Memory> {
        match self.visible("memory")? {
            None => Ok(Memory::default()),
            Some(tree) => memory_bounds(&tree, control),
        }
    }

    fn cpu(&self) -> io::Result<Vec<CpuBudget>> {
        match self.visible("cpu")? {
            None => Ok(Vec::new()),
            Some(tree) => cpu_bounds(&tree, control),
        }
    }
}

pub(crate) fn limits() -> (io::Result<Memory>, io::Result<Vec<CpuBudget>>) {
    match Layout::current() {
        Ok(layout) => (layout.memory(), layout.cpu()),
        Err(error) => (Err(error), Err(invalid())),
    }
}

pub(crate) fn live_memory() -> io::Result<Memory> {
    Layout::current()?.memory()
}

/// Resolve the quota and v2 counter source from the same membership snapshot.
pub(crate) fn cpu_observation() -> (Option<Vec<CpuBudget>>, Option<PathBuf>) {
    let tree = match Layout::current().and_then(|layout| layout.visible("cpu")) {
        Ok(Some(tree)) => tree,
        Ok(None) => return (Some(Vec::new()), None),
        Err(_) => return (None, None),
    };
    let limit = cpu_bounds(&tree, control).ok();
    let stat = (tree.version == Version::V2).then(|| tree.leaf.join("cpu.stat"));
    (limit, stat)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    impl Layout {
        fn resolve(&self, controller: &str) -> io::Result<Option<Hierarchy>> {
            self.select(controller, |_| Ok(()))
        }
    }

    fn layout(membership: &str, mounts: &str) -> Layout {
        Layout {
            membership: membership.to_string(),
            mounts: mounts.lines().filter_map(mount).collect(),
        }
    }

    fn read_files<'a>(
        entries: &'a [(&str, &str)],
    ) -> impl Fn(&Path) -> io::Result<Option<String>> + 'a {
        |path| match entries.iter().find(|(f, _)| Path::new(f) == path) {
            Some((_, "denied")) => Err(io::ErrorKind::PermissionDenied.into()),
            Some((_, value)) => Ok(Some(value.to_string())),
            None => Ok(None),
        }
    }

    fn v2() -> Hierarchy {
        layout(
            "0::/jobs/bench\n",
            "1 2 0:32 / /cg rw shared:2 - cgroup2 none rw",
        )
        .resolve("memory")
        .unwrap()
        .unwrap()
    }

    #[test]
    fn combined_v1_controllers_and_named_hierarchies_match_whole_names() {
        let mounts = "1 2 0:3 / /cpuacct rw - cgroup cpuacct rw,cpuacct\n\
                      2 3 0:4 / /cores rw - cgroup cpu,cpuacct rw,cpuacct,cpu\n\
                      3 4 0:5 /jobs /space\\040limit rw - cgroup none rw,memory\n\
                      4 5 0:6 / /unified rw - cgroup2 cgroup rw";
        let groups = layout(
            "0::/system\n2:memory:/jobs/bench\n3:cpu,cpuacct:/jobs/bench\n4:name=systemd:/session",
            mounts,
        );
        let mem = groups.resolve("memory").unwrap().unwrap();
        assert_eq!(mem.leaf, Path::new("/space limit/bench"));
        let values = read_files(&[
            ("/space limit/bench/memory.limit_in_bytes", "268435456"),
            ("/space limit/bench/memory.usage_in_bytes", "209715200"),
            ("/space limit/memory.limit_in_bytes", "9223372036854771712"),
        ]);
        assert_eq!(
            memory_bounds(&mem, values).unwrap(),
            Memory {
                limit: Some(256 << 20),
                remaining: Some(56 << 20),
            }
        );
        let cpu = groups.resolve("cpu").unwrap().unwrap();
        let values = read_files(&[
            ("/cores/jobs/bench/cpu.cfs_quota_us", "-1"),
            ("/cores/jobs/bench/cpu.cfs_period_us", "100000"),
            ("/cores/jobs/cpu.cfs_quota_us", "50000"),
            ("/cores/jobs/cpu.cfs_period_us", "100000"),
            ("/cores/jobs/cpu.cfs_burst_us", "5000"),
            ("/cores/cpu.cfs_quota_us", "10000"),
            ("/cores/cpu.cfs_period_us", "10000"),
        ]);
        let budgets = cpu_bounds(&cpu, values).unwrap();
        assert_eq!(budgets.len(), 2);
        assert_eq!(budgets[0].burst_us, Some(5_000));
        assert_eq!(budgets[1].burst_us, None);
        assert_eq!(CpuBudget::tightest(&budgets), Some(0.5));
        assert!(memory_bounds(&mem, read_files(&[])).is_err());
    }

    #[test]
    fn cpu_chain_preserves_equal_rates_and_nonbinding_ancestors() {
        let files = [
            ("/cg/jobs/bench/cpu.max", "50000 100000"),
            ("/cg/jobs/bench/cpu.max.burst", "1000"),
            ("/cg/jobs/cpu.max", "500000 1000000"),
            ("/cg/cpu.max", "200000 100000"),
        ];
        let budgets = cpu_bounds(&v2(), read_files(&files)).unwrap();
        assert_eq!(budgets.len(), 3);
        assert_eq!(budgets[0].period_us, 100_000);
        assert_eq!(budgets[0].burst_us, Some(1_000));
        assert_eq!(budgets[1].period_us, 1_000_000);
        assert_eq!(budgets[2].quota_us, 200_000);
        assert_eq!(CpuBudget::tightest(&budgets), Some(0.5));
        for (index, invalid) in [
            (1, "denied"),
            (1, "50001"),
            (2, "1 1000"),
            (3, "1000 1000001"),
        ] {
            let mut bad = files;
            bad[index].1 = invalid;
            assert!(cpu_bounds(&v2(), read_files(&bad)).is_err());
        }
    }

    #[test]
    fn a_denied_quota_read_is_distinct_from_a_visible_unlimited_budget() {
        use crate::cpu::CpuQuota;
        let v1 = layout("2:cpu:/work\n", "1 2 0:4 / /cores rw - cgroup none rw,cpu")
            .resolve("cpu")
            .unwrap()
            .unwrap();
        let observed = |tree: &Hierarchy, entries: &[(&str, &str)]| {
            CpuQuota::from_budgets(cpu_bounds(tree, read_files(entries)).ok().as_deref())
        };
        let mut legacy = [
            ("/cores/work/cpu.cfs_quota_us", "-1"),
            ("/cores/work/cpu.cfs_period_us", "100000"),
            ("/cores/cpu.cfs_quota_us", "-1"),
            ("/cores/cpu.cfs_period_us", "100000"),
        ];
        assert_eq!(observed(&v1, &legacy), CpuQuota::NoVisibleLimit);
        legacy[2].1 = "denied";
        assert_eq!(observed(&v1, &legacy), CpuQuota::Unresolved);
        let mut unified = [
            ("/cg/jobs/bench/cpu.max", "max 100000"),
            ("/cg/jobs/cpu.max", "max 100000"),
        ];
        assert_eq!(observed(&v2(), &unified), CpuQuota::NoVisibleLimit);
        unified[0].1 = "50000 100000";
        assert_eq!(observed(&v2(), &unified), CpuQuota::Limited(0.5));
        unified[1].1 = "denied";
        assert_eq!(observed(&v2(), &unified), CpuQuota::Unresolved);
    }

    #[test]
    fn visible_mount_with_most_ancestors_wins_and_paths_do_not_escape() {
        let mounts = "1 2 0:4 /jobs /cg rw - cgroup2 none rw\n\
                      2 3 0:4 / /wide\\040space rw - cgroup2 none rw\n\
                      3 4 0:4 /job /short rw - cgroup2 none rw";
        let groups = layout("0::/jobs/tenant:a\n", mounts);
        let tree = groups.resolve("cpu").unwrap().unwrap();
        assert_eq!(tree.leaf, Path::new("/wide space/jobs/tenant:a"));
        assert_eq!(tree.directories().count(), 3);
        assert!(layout("0::/../host", mounts).resolve("cpu").is_err());
        assert!(layout("0::/jobs/x", "").resolve("memory").is_err());
        assert!(layout("2:cpuacct:/jobs/x", mounts)
            .resolve("cpu")
            .unwrap()
            .is_none());
        assert!(layout("0::/jobs/x", "1 2 0:4 /job /a rw - cgroup2 c rw")
            .resolve("cpu")
            .is_err());
        assert_eq!(mount_path("/a\\134040b").unwrap(), Path::new("/a\\040b"));
    }

    #[test]
    fn a_covered_mount_yields_only_to_one_with_the_same_ancestors() {
        let mounts = "1 2 0:4 / /first rw - cgroup2 none rw\n\
                      2 3 0:4 / /second rw - cgroup2 none rw\n\
                      3 4 0:4 /jobs /narrow rw - cgroup2 none rw";
        let groups = layout("0::/jobs/bench\n", mounts);
        let except = |covered: &'static [&str]| {
            groups.select("cpu", move |tree| {
                if covered.iter().any(|root| Path::new(root) == tree.root) {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            })
        };
        assert_eq!(except(&[]).unwrap().unwrap().root, Path::new("/second"));
        let tree = except(&["/second"]).unwrap().unwrap();
        assert_eq!(tree.leaf, Path::new("/first/jobs/bench"));
        // The narrow mount hides the root group, so its limits would vanish.
        assert!(except(&["/first", "/second"]).is_err());
    }

    #[test]
    fn a_v2_reclaim_threshold_bounds_memory_like_a_hard_limit() {
        let mut files = [
            ("/cg/jobs/bench/memory.max", "max"),
            ("/cg/jobs/bench/memory.high", "max"),
            ("/cg/jobs/memory.max", "2147483648"),
            ("/cg/jobs/memory.high", "1073741824"),
            ("/cg/jobs/memory.current", "943718400"),
        ];
        let expected = Memory {
            limit: Some(1 << 30),
            remaining: Some(124 << 20),
        };
        assert_eq!(memory_bounds(&v2(), read_files(&files)).unwrap(), expected);
        // The hard limit still applies when it is the lower of the two.
        files[2].1 = "1073741824";
        files[3].1 = "2147483648";
        assert_eq!(memory_bounds(&v2(), read_files(&files)).unwrap(), expected);
        for bad in ["denied", "NaN", ""] {
            files[3].1 = bad;
            assert!(memory_bounds(&v2(), read_files(&files)).is_err());
        }
    }

    #[test]
    fn headroom_uses_every_finite_ancestor_and_propagates_missing_usage() {
        for (child, parent, remaining) in [
            ("1", "980", Some(44)),
            ("denied", "1", None),
            ("1", "denied", None),
            ("400", "0", Some(0)),
        ] {
            let values = [
                ("/cg/jobs/bench/memory.max", "256"),
                ("/cg/jobs/bench/memory.current", child),
                ("/cg/jobs/memory.max", "1024"),
                ("/cg/jobs/memory.current", parent),
            ];
            let bounds = memory_bounds(&v2(), read_files(&values)).unwrap();
            assert_eq!(
                bounds,
                Memory {
                    limit: Some(256),
                    remaining
                }
            );
        }
        let files = read_files(&[("/cg/jobs/bench/memory.max", "1024")]);
        assert_eq!(memory_bounds(&v2(), files).unwrap().remaining, None);
    }

    #[test]
    fn unlimited_disabled_inaccessible_and_zero_are_distinct() {
        let values = read_files(&[
            ("/cg/jobs/memory.max", "max\n"),
            ("/cg/jobs/cpu.max", "max 100000\n"),
        ]);
        assert_eq!(memory_bounds(&v2(), &values).unwrap(), Memory::default());
        assert!(cpu_bounds(&v2(), &values).unwrap().is_empty());
        let zero = read_files(&[
            ("/cg/jobs/memory.max", "0"),
            ("/cg/jobs/memory.current", "0"),
        ]);
        assert_eq!(memory_bounds(&v2(), zero).unwrap().remaining, Some(0));
        for bad in ["denied", "NaN", "-1", "", "123 extra"] {
            let files = [("/cg/jobs/memory.max", bad)];
            assert!(memory_bounds(&v2(), read_files(&files)).is_err());
        }
        assert!(finite_budget("100", "0", "max").is_err());
        let values = read_files(&[
            ("/cg/jobs/cpu.max", "200000 100000"),
            ("/cg/jobs/bench/cpu.max", "25000 100000"),
        ]);
        assert_eq!(
            CpuBudget::tightest(&cpu_bounds(&v2(), values).unwrap()),
            Some(0.25)
        );
    }
}
