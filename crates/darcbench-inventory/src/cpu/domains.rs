//! Cache sharing visible to a Linux workload coordinator.
//!
//! Keep full hardware masks only during discovery. A class counts disjoint
//! caches with the same geometry and number of allowed CPUs. Numbering and
//! CPUs outside the permitted set are not part of the published identity.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{affinity, cpu_ids_bounded, parse_size_kib, CpuInfo};

// Bound the number of sysfs visits, expansion of malformed masks and
// retained evidence. An incomplete sweep cannot support a cache claim.
const MAX_CPUS: usize = 4096;
const MAX_MEMBERS: usize = 8192;
const MAX_CLASSES: usize = 16;
const MAX_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheKind {
    Data,
    Unified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheClass {
    pub level: u8,
    pub kind: CacheKind,
    pub size_bytes: u64,
    /// Logical CPUs reported in the full sharing mask of each cache.
    pub shared_by: usize,
    /// Logical CPUs in that mask and in the coordinator's affinity set.
    pub allowed_cpus: usize,
    /// Number of distinct caches represented by this row.
    pub domains: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheDomains {
    pub l2: Vec<CacheClass>,
    pub last_level: Vec<CacheClass>,
}

impl CpuInfo {
    /// A quota restricts CPU time. It does not choose which CPU can run
    /// the coordinator or a worker inheriting its affinity.
    pub fn coordinator_affinity_matches(&self) -> bool {
        self.affinity_cpu_ids.is_some() && self.affinity_cpu_ids == affinity()
    }

    /// Read outside measured windows. An absent or conflicting hierarchy
    /// must never be interpreted as one shared cache.
    pub fn cache_domains(&self) -> Option<CacheDomains> {
        if !self.coordinator_affinity_matches() {
            return None;
        }
        let allowed = self.affinity_cpu_ids.as_deref()?;
        let representative = *allowed.first()?;
        if self.frequency_cpu != Some(representative) {
            return None;
        }
        let matches = |cache: &Entry| {
            let name = format!("L{}", cache.level);
            self.caches.iter().any(|row| {
                row.level == name
                    && row.size_bytes == cache.size_bytes
                    && row.shared_by == Some(cache.members.len())
            })
        };
        // The v3 plan is pinned to the original representative CPU. Do
        // not silently substitute a different reference for its byte counts.
        let domains = collect(allowed, |id| {
            let root = format!("/sys/devices/system/cpu/cpu{id}/cache");
            let (l2, last) = read_caches(Path::new(&root))?;
            if id == representative
                && (!matches(&l2)
                    || !matches(&last)
                    || self.caches.iter().map(|row| row.size_bytes).max() != Some(last.size_bytes))
            {
                return None;
            }
            Some((l2, last))
        })?;
        self.coordinator_affinity_matches().then_some(domains)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    level: u8,
    kind: CacheKind,
    size_bytes: u64,
    members: Vec<usize>,
}

fn attribute(path: &Path, name: &str, limit: u64) -> Option<String> {
    let mut text = String::new();
    let n = std::fs::File::open(path.join(name))
        .ok()?
        .take(limit + 1)
        .read_to_string(&mut text)
        .ok()?;
    (n as u64 <= limit).then(|| text.trim().to_owned())
}

fn read_caches(root: &Path) -> Option<(Entry, Entry)> {
    let mut levels = BTreeMap::new();
    for (i, item) in std::fs::read_dir(root).ok()?.enumerate() {
        if i >= MAX_ENTRIES {
            return None;
        }
        let dir = item.ok()?;
        let name = dir.file_name();
        let Some(suffix) = name.to_str()?.strip_prefix("index") else {
            continue;
        };
        suffix.parse::<u32>().ok()?;
        let path = dir.path();
        let level: u8 = attribute(&path, "level", 32)?.parse().ok()?;
        let kind = match attribute(&path, "type", 32)?.as_str() {
            "Instruction" => continue,
            "Data" => CacheKind::Data,
            "Unified" => CacheKind::Unified,
            _ => return None,
        };
        if level < 2 {
            continue;
        }
        let size_bytes = parse_size_kib(&attribute(&path, "size", 64)?)?;
        let members = cpu_ids_bounded(&attribute(&path, "shared_cpu_list", 65536)?, MAX_MEMBERS)?;
        if levels
            .insert(
                level,
                Entry {
                    level,
                    kind,
                    size_bytes,
                    members,
                },
            )
            .is_some()
        {
            return None;
        }
    }
    let l2 = levels.get(&2)?.clone();
    let (_, last) = levels.pop_last()?;
    Some((l2, last))
}

/// Each member can claim only one group per partition. A different listing
/// with the same first CPU must agree in full. Groups with different first
/// CPUs must be disjoint, including the part outside our affinity.
#[derive(Default)]
struct Partition {
    groups: BTreeMap<usize, (Entry, usize)>,
    covered: BTreeSet<usize>,
}

impl Partition {
    fn add(&mut self, cpu: usize, cache: Entry) -> Option<()> {
        if cache.size_bytes == 0
            || cache.size_bytes > u64::MAX / (2 * MAX_CPUS as u64)
            || cache.members.binary_search(&cpu).is_err()
        {
            return None;
        }
        let key = *cache.members.first()?;
        if let Some((known, n)) = self.groups.get_mut(&key) {
            if *known != cache {
                return None;
            }
            *n += 1;
        } else {
            if self.covered.len() + cache.members.len() > MAX_MEMBERS
                || !cache.members.iter().all(|&id| self.covered.insert(id))
            {
                return None;
            }
            self.groups.insert(key, (cache, 1));
        }
        Some(())
    }

    fn classes(self) -> Option<Vec<CacheClass>> {
        let mut counts = BTreeMap::new();
        for (cache, allowed_cpus) in self.groups.into_values() {
            let row = CacheClass {
                level: cache.level,
                kind: cache.kind,
                size_bytes: cache.size_bytes,
                shared_by: cache.members.len(),
                allowed_cpus,
                domains: 0,
            };
            *counts.entry(row).or_insert(0) += 1;
            if counts.len() > MAX_CLASSES {
                return None;
            }
        }
        Some(
            counts
                .into_iter()
                .map(|(row, domains)| CacheClass { domains, ..row })
                .collect(),
        )
    }
}

fn collect(
    allowed: &[usize],
    mut read: impl FnMut(usize) -> Option<(Entry, Entry)>,
) -> Option<CacheDomains> {
    if allowed.is_empty() || allowed.len() > MAX_CPUS || allowed.windows(2).any(|v| v[0] >= v[1]) {
        return None;
    }
    let mut l2 = Partition::default();
    let mut last_level = Partition::default();
    for &cpu in allowed {
        let (private, last) = read(cpu)?;
        if !private
            .members
            .iter()
            .all(|id| last.members.binary_search(id).is_ok())
        {
            return None;
        }
        l2.add(cpu, private)?;
        last_level.add(cpu, last)?;
    }
    Some(CacheDomains {
        l2: l2.classes()?,
        last_level: last_level.classes()?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn entry(level: u8, size_bytes: u64, ids: &[usize]) -> Entry {
        Entry {
            level,
            size_bytes,
            members: ids.to_vec(),
            kind: CacheKind::Unified,
        }
    }

    fn pair(cpu: usize, group: &[usize]) -> (Entry, Entry) {
        (entry(2, 256 << 10, &[cpu]), entry(3, 45 << 20, group))
    }

    #[test]
    fn sparse_affinity_neither_prorates_nor_double_counts_a_cache() {
        let read = |id| {
            Some(pair(
                id,
                if id < 10 {
                    &[0, 2, 4, 6]
                } else {
                    &[10, 12, 14, 16]
                },
            ))
        };
        let sparse = collect(&[2, 10], read).unwrap();
        assert_eq!(sparse.l2[0].domains, 2);
        assert_eq!(sparse.last_level.len(), 1);
        let group = sparse.last_level[0];
        assert_eq!(group.size_bytes, 45 << 20);
        assert_eq!(
            (group.domains, group.allowed_cpus, group.shared_by),
            (2, 1, 4)
        );
        assert_eq!(collect(&[4, 16], read).unwrap(), sparse);
        let one = collect(&[2, 4], read).unwrap();
        assert_eq!(one.last_level[0].domains, 1);
        assert_eq!(one.last_level[0].allowed_cpus, 2);
        let mixed = collect(&[2, 4, 16], read).unwrap();
        assert_eq!(mixed.last_level.len(), 2);
        assert_eq!(mixed.last_level[0].allowed_cpus, 1);
    }

    #[test]
    fn shared_masks_must_agree_even_outside_the_affinity_set() {
        let ids = [2, 10];
        for (a, b) in [
            (&[2, 7][..], &[7, 10][..]),
            (&[2, 10], &[10]),
            (&[2, 7], &[2, 10]),
            (&[7], &[10]),
        ] {
            assert!(collect(&ids, |id| Some(pair(id, if id == 2 { a } else { b }))).is_none());
        }
        for kind in ["size", "level", "type", "subset"] {
            assert!(collect(&ids, |cpu| {
                let (mut l2, mut llc) = pair(cpu, &ids);
                if cpu == 10 {
                    match kind {
                        "size" => llc.size_bytes *= 2,
                        "level" => llc.level = 4,
                        "type" => llc.kind = CacheKind::Data,
                        _ => l2.members = vec![7, 10],
                    }
                }
                Some((l2, llc))
            })
            .is_none());
        }
        assert!(collect(&ids, |id| (id == 2).then(|| pair(id, &ids))).is_none());
    }

    #[test]
    fn invalid_and_excessive_topology_returns_no_partial_counts() {
        for set in [vec![], vec![1, 1], vec![8, 4], (0..=MAX_CPUS).collect()] {
            assert!(collect(&set, |id| Some(pair(id, &[id]))).is_none());
        }
        assert!(collect(&[0], |id| Some((
            entry(2, u64::MAX, &[id]),
            entry(3, 64, &[id])
        )))
        .is_none());
        let ids = (0..=MAX_CLASSES).collect::<Vec<_>>();
        assert!(collect(&ids, |id| Some((
            entry(2, (id as u64 + 1) << 16, &[id]),
            entry(3, 16 << 20, &[id])
        )))
        .is_none());
        assert!(cpu_ids_bounded("0-8192", MAX_MEMBERS).is_none());
        assert!(cpu_ids_bounded("1-2,2", MAX_MEMBERS).is_none());
    }

    #[test]
    fn discover_highest_data_level_independently_of_index_order() {
        use std::fs;
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        fs::create_dir(&root).unwrap();
        let add = |index, level, kind, size| {
            let dir = root.join(format!("index{index}"));
            fs::create_dir(&dir).unwrap();
            for (name, content) in [
                ("level", level),
                ("type", kind),
                ("size", size),
                ("shared_cpu_list", "2-3"),
            ] {
                fs::write(dir.join(name), content).unwrap();
            }
        };
        add(1, "4", "Instruction", "128M");
        add(9, "2", "Data", "256K");
        let (l2, last) = read_caches(&root).unwrap();
        assert_eq!(l2, last);
        assert_eq!(l2.kind, CacheKind::Data);
        add(0, "3", "Unified", "8M");
        let (_, last) = read_caches(&root).unwrap();
        assert_eq!(last, entry(3, 8 << 20, &[2, 3]));
        fs::remove_file(root.join("index0/shared_cpu_list")).unwrap();
        assert!(read_caches(&root).is_none());
        fs::remove_dir_all(&root).unwrap();
    }
}
