//! Verify the 3.1.2 cache envelope from the signed histogram. Equal
//! histograms cannot establish actual worker placement or cache hits.

use super::Plan;
use darcbench_inventory::{
    cpu::domains::{CacheClass, CacheDomains},
    Inventory,
};
use darcbench_protocol::{
    metrics::{ModuleStatus, WarningCode},
    ModuleResult,
};
use serde::Deserialize;
use serde_json::{json, Value};

const DOMAINS: &str = "context.cache_domains";
const REVIEW: &str = "context.cache_review";
const UNKNOWN: &str =
    "Cache domain coverage is incomplete. The agent cannot establish the available cache capacity.";
const AT_RISK: &str = "Cache domain check failed. A streaming buffer may be too small or the cache probe may exceed its L2 share. See cache_review.";

pub(super) fn domain_warning(message: &str) -> bool {
    matches!(message, UNKNOWN | AT_RISK)
}

struct Totals {
    allowed: usize,
    hardware: usize,
    count: usize,
}

fn identity(c: &CacheClass) -> CacheClass {
    CacheClass { domains: 0, ..*c }
}

fn partition(rows: &[CacheClass]) -> Result<Totals, &'static str> {
    if rows
        .windows(2)
        .any(|pair| identity(&pair[0]) >= identity(&pair[1]))
    {
        return Err(DOMAINS);
    }
    let mut n = Totals {
        allowed: 0,
        hardware: 0,
        count: 0,
    };
    for row in rows {
        if row.level < 2
            || !(1..=4096).contains(&row.domains)
            || !(1..=8192).contains(&row.shared_by)
            || !(1..=row.shared_by).contains(&row.allowed_cpus)
            || !(1..=u64::MAX / 8192).contains(&row.size_bytes)
        {
            return Err(DOMAINS);
        }
        n.allowed += row.allowed_cpus * row.domains;
        n.hardware += row.shared_by * row.domains;
        n.count += row.domains;
    }
    if n.allowed > 4096 || n.hardware > 8192 {
        return Err(DOMAINS);
    }
    Ok(n)
}

// A complete L2 sharing mask must fit inside its last-level mask,
// including CPUs outside affinity. The histogram omits CPU numbers,
// so these are necessary conditions, not a reconstruction of the masks.
fn fits(l2: &CacheClass, last: &CacheClass) -> bool {
    if last.level == 2 {
        identity(l2) == identity(last) && l2.domains >= last.domains
    } else {
        l2.allowed_cpus <= last.allowed_cpus
            && l2.shared_by - l2.allowed_cpus <= last.shared_by - last.allowed_cpus
    }
}

fn decode(
    raw: &Value,
    plan: &Plan<'_>,
    workers: u64,
    inventory: Option<&Inventory>,
) -> Result<CacheDomains, &'static str> {
    for key in ["l2", "last_level"] {
        if !raw
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|a| (1..=16).contains(&a.len()))
        {
            return Err(DOMAINS);
        }
    }
    let domains = CacheDomains::deserialize(raw).map_err(|_| DOMAINS)?;
    // Serde can decode a struct from a sequence of fields too. Require
    // the single JSON object form used by the comparison fingerprint.
    if &json!(domains) != raw {
        return Err(DOMAINS);
    }
    let l2 = partition(&domains.l2)?;
    let last = partition(&domains.last_level)?;
    if l2.allowed != last.allowed
        || l2.hardware > last.hardware
        || l2.count < last.count
        || workers == 0
        || workers > l2.allowed as u64
        || plan.l2_assumed
        || plan.llc_assumed
        || domains
            .l2
            .iter()
            .any(|p| p.level != 2 || !domains.last_level.iter().any(|q| fits(p, q)))
        || domains
            .last_level
            .iter()
            .any(|q| !domains.l2.iter().any(|p| fits(p, q)))
    {
        return Err(DOMAINS);
    }
    if let Some(inv) = inventory {
        let cpu = &inv.cpu;
        let allowed = cpu.affinity_cpu_ids.as_deref().ok_or(DOMAINS)?;
        if allowed.len() != last.allowed || allowed.first().copied() != cpu.frequency_cpu {
            return Err(DOMAINS);
        }
    }
    let observed = |c: &CacheClass, bytes| {
        c.size_bytes == bytes
            && inventory.is_none_or(|inv| {
                let level = format!("L{}", c.level);
                inv.cpu.caches.iter().any(|row| {
                    row.level == level
                        && row.size_bytes == bytes
                        && row.shared_by == Some(c.shared_by)
                })
            })
    };
    if !domains.l2.iter().any(|p| {
        observed(p, plan.l2_bytes)
            && domains
                .last_level
                .iter()
                .any(|q| observed(q, plan.llc_bytes) && fits(p, q))
    }) {
        return Err(DOMAINS);
    }
    Ok(domains)
}

fn review(
    mut domains: CacheDomains,
    plan: &Plan<'_>,
    workers: u64,
) -> Result<(Value, bool), &'static str> {
    // Consume groups in descending order without expanding untrusted counts.
    domains
        .last_level
        .sort_by_key(|c| std::cmp::Reverse(c.size_bytes));
    let largest = domains.last_level.first().ok_or(DOMAINS)?.size_bytes;
    let mut slots = workers;
    let mut capacity = 0;
    let mut count = 0;
    for c in domains.last_level {
        let used = slots.min(c.domains as u64);
        slots -= used;
        capacity += used * c.size_bytes;
        count += c.domains;
    }
    let l2 = domains
        .l2
        .iter()
        .map(|c| c.size_bytes)
        .max()
        .ok_or(DOMAINS)?;
    let allowance = domains
        .l2
        .iter()
        .map(|c| c.size_bytes / workers.min(c.allowed_cpus as u64))
        .min()
        .ok_or(DOMAINS)?;
    let single = plan.single_bytes / 2 < largest.max(l2);
    let multi = plan.multi_bytes_aggregate / 2 < capacity || plan.multi_bytes_per_thread / 2 < l2;
    let spill = plan.cache_bytes > allowance;
    Ok((
        json!({
            "last_level_domains": count, "largest_llc_bytes": largest,
            "concurrent_llc_bytes": capacity, "largest_l2_bytes": l2,
            "shared_l2_bytes_per_worker": allowance,
            "single_small": single, "multi_small": multi, "cache_may_spill": spill,
        }),
        single || multi || spill,
    ))
}

pub(super) fn check(
    module: &ModuleResult,
    plan: &Plan<'_>,
    workers: u64,
    inventory: Option<&Inventory>,
) -> Result<(), &'static str> {
    let raw = module.context.get("cache_domains").ok_or(DOMAINS)?;
    let (expected, warning) = if raw.is_null() {
        (Value::Null, Some(UNKNOWN))
    } else {
        let domains = decode(raw, plan, workers, inventory)?;
        let (expected, risk) = review(domains, plan, workers)?;
        (expected, risk.then_some(AT_RISK))
    };
    if module.context.get("cache_review") != Some(&expected) {
        return Err(REVIEW);
    }
    let mut observed = module
        .warnings
        .iter()
        .filter(|w| domain_warning(&w.message));
    match (observed.next(), warning) {
        (None, None) => Ok(()),
        (Some(w), Some(expected))
            if w.message == expected
                && w.metric_key.is_none()
                && w.code == WarningCode::ValidationFailed
                && observed.next().is_none()
                && module.status == ModuleStatus::Degraded =>
        {
            Ok(())
        }
        _ => Err("warnings"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::evidence::{
        contract_tests::fixture,
        io_tests::{inspect, quick_bundle},
    };
    use darcbench_inventory::cpu::CacheLevel;

    fn four_llcs() -> ModuleResult {
        let mut m = fixture("memory.bandwidth");
        assert_eq!(m.context["threads"], 8);
        let plan = &m.context["plan"];
        assert_eq!(plan["multi_bytes_aggregate"], 32 << 20);
        m.context["cache_domains"] = json!({
            "l2": [{"level":2,"kind":"unified","size_bytes":262144,
                    "shared_by":2,"allowed_cpus":2,"domains":4}],
            "last_level": [{"level":3,"kind":"unified","size_bytes":8388608,
                    "shared_by":2,"allowed_cpus":2,"domains":4}],
        });
        m.context["cache_review"] = json!({
            "last_level_domains":4,"largest_llc_bytes":8388608,
            "concurrent_llc_bytes":33554432,"largest_l2_bytes":262144,
            "shared_l2_bytes_per_worker":131072,
            "single_small":false,"multi_small":true,"cache_may_spill":false,
        });
        m.warnings.last_mut().unwrap().message = AT_RISK.into();
        m
    }

    #[test]
    fn unknown_or_small_working_sets_require_their_own_degradation() {
        for m in [fixture("memory.bandwidth"), four_llcs()] {
            inspect(&m).unwrap();
            for field in ["cache_review", "cache_domains"] {
                let mut missing = m.clone();
                missing.context.remove(field);
                assert!(inspect(&missing).is_err());
            }
            let mut hidden = m.clone();
            hidden.warnings.pop();
            assert_eq!(inspect(&hidden).unwrap_err().field, "module.status");
            hidden.status = ModuleStatus::Completed;
            assert_eq!(inspect(&hidden).unwrap_err().field, "warnings");
            let mut misplaced = m.clone();
            misplaced.warnings.last_mut().unwrap().metric_key = Some("cache_read.single".into());
            assert_eq!(inspect(&misplaced).unwrap_err().field, "warnings");
            let mut bad = m;
            bad.context["cache_review"]["multi_small"] = json!(false);
            assert_eq!(inspect(&bad).unwrap_err().field, REVIEW);
        }
    }

    #[test]
    fn comparison_geometry_is_bounded_and_canonical() {
        let module = four_llcs();
        let row = &module.context["cache_domains"]["last_level"][0];
        for value in [
            json!(vec![row; 17]),
            json!([]),
            json!([row, row]),
            json!([[3, "unified", 8388608, 2, 2, 4]]),
        ] {
            let mut m = module.clone();
            m.context["cache_domains"]["last_level"] = value;
            assert_eq!(inspect(&m).unwrap_err().field, DOMAINS);
        }
        for (field, val) in [
            ("domains", json!(0)),
            ("domains", json!(u64::MAX)),
            ("level", json!(1)),
            ("level", json!(2)),
            ("kind", json!("instruction")),
            ("shared_by", json!(1)),
            ("allowed_cpus", json!(0)),
            ("allowed_cpus", json!(3)),
            ("size_bytes", json!(u64::MAX)),
            ("phantom", json!(true)),
        ] {
            let mut m = module.clone();
            m.context["cache_domains"]["last_level"][0][field] = val;
            assert_eq!(inspect(&m).unwrap_err().field, DOMAINS, "{field}");
        }
    }

    #[test]
    fn the_representative_cache_and_total_affinity_are_signed_facts() {
        let m = four_llcs();
        let mut inv = quick_bundle(m.clone()).environment;
        let cpu = &mut inv.cpu;
        cpu.frequency_cpu = Some(4);
        cpu.affinity_cpu_ids = Some((4..12).collect());
        cpu.affinity_cpu_count = Some(8);
        cpu.caches = vec![
            CacheLevel {
                level: "L2".into(),
                size_bytes: 262144,
                shared_by: Some(2),
            },
            CacheLevel {
                level: "L3".into(),
                size_bytes: 8388608,
                shared_by: Some(2),
            },
        ];
        let verify = |inv: &Inventory| {
            let plan = Plan::deserialize(&m.context["plan"]).unwrap();
            check(&m, &plan, 8, Some(inv))
        };
        verify(&inv).unwrap();
        for alter in ["cpu", "count", "sharing", "level"] {
            let mut bad = inv.clone();
            match alter {
                "cpu" => bad.cpu.frequency_cpu = Some(0),
                "count" => bad.cpu.affinity_cpu_ids = Some((4..13).collect()),
                "sharing" => bad.cpu.caches[1].shared_by = Some(8),
                _ => bad.cpu.caches[0].level = "L1d".into(),
            }
            assert_eq!(verify(&bad).unwrap_err(), DOMAINS, "{alter}");
        }
    }
}
