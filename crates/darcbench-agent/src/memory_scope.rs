//! Interpret the frozen v3 working sets against the allowed data caches.
//! Only the coordinator observes sysfs. The timed kernels remain portable.

use darcbench_inventory::cpu::{domains::CacheDomains, CpuInfo};
use darcbench_modules::{
    memory_bandwidth::Plan, module::ModuleReporter, ModuleOutput, ModuleParams,
};
use darcbench_protocol::metrics::{Warning, WarningCode};
use serde::Serialize;
use serde_json::json;

#[derive(Debug, Serialize)]
pub(crate) struct MemoryScope {
    pub threads: u64,
    pub single_bytes: u64,
    pub multi_bytes_per_thread: u64,
    pub multi_bytes_aggregate: u64,
    pub cache_bytes: u64,
    pub peak_alloc_bytes: u64,
    pub budget_bytes: u64,
    pub cache_domains: Option<CacheDomains>,
    pub cache_review: Option<CacheReview>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CacheReview {
    pub last_level_domains: usize,
    pub largest_llc_bytes: u64,
    pub concurrent_llc_bytes: u64,
    pub largest_l2_bytes: u64,
    pub shared_l2_bytes_per_worker: u64,
    pub single_small: bool,
    pub multi_small: bool,
    pub cache_may_spill: bool,
}

impl MemoryScope {
    pub(crate) fn observe(cpu: &CpuInfo, params: &ModuleParams) -> Self {
        let plan = Plan::for_machine(&params.facts, params.effective_threads());
        Self::from_plan(plan, cpu.cache_domains())
    }

    pub(crate) fn record(
        mut self,
        cpu: &CpuInfo,
        output: &mut ModuleOutput,
        reporter: &dyn ModuleReporter,
    ) {
        // The snapshot must still cover the allowed CPUs on return. A
        // transient change between observations can escape detection.
        if !cpu.coordinator_affinity_matches() {
            self.cache_domains = None;
            self.cache_review = None;
        }
        self.attach(output, reporter);
    }

    fn attach(self, output: &mut ModuleOutput, reporter: &dyn ModuleReporter) {
        output
            .context
            .insert("cache_domains".into(), json!(self.cache_domains));
        output
            .context
            .insert("cache_review".into(), json!(self.cache_review));
        let message = match self.cache_review {
            None => "Cache domain coverage is incomplete. The agent cannot establish the available cache capacity.",
            Some(r) if r.single_small || r.multi_small || r.cache_may_spill =>
                "Cache domain check failed. A streaming buffer may be too small or the cache probe may exceed its L2 share. See cache_review.",
            Some(_) => return,
        };
        let warning = Warning {
            code: WarningCode::ValidationFailed,
            message: message.into(),
            metric_key: None,
        };
        reporter.warn(warning.clone());
        output.warnings.push(warning);
    }

    fn from_plan(plan: Plan, domains: Option<CacheDomains>) -> Self {
        Self {
            threads: plan.threads,
            single_bytes: plan.single_bytes,
            multi_bytes_per_thread: plan.multi_bytes,
            multi_bytes_aggregate: plan.multi_bytes.saturating_mul(plan.threads),
            cache_bytes: plan.cache_bytes,
            peak_alloc_bytes: plan.peak_alloc_bytes,
            budget_bytes: plan.budget_bytes,
            cache_review: domains.as_ref().map(|d| CacheReview::assess(plan, d)),
            cache_domains: domains,
        }
    }
}

impl CacheReview {
    /// Consider the permitted placement with the largest simultaneous LLC
    /// capacity. Cache sizes and counts were bounded during inventory.
    fn assess(plan: Plan, domains: &CacheDomains) -> Self {
        let mut capacities: Vec<_> = domains
            .last_level
            .iter()
            .flat_map(|c| std::iter::repeat_n(c.size_bytes, c.domains))
            .collect();
        capacities.sort_unstable_by(|a, b| b.cmp(a));
        let largest_llc_bytes = capacities.first().copied().unwrap_or_default();
        let concurrent_llc_bytes = capacities.iter().take(plan.threads as usize).sum::<u64>();
        let largest_l2_bytes = domains.l2.iter().map(|c| c.size_bytes).max().unwrap_or(0);
        // At most one worker per logical CPU at an instant. This is an
        // allowance under that placement, not proof of cache residency.
        let shared_l2_bytes_per_worker = domains
            .l2
            .iter()
            .map(|c| c.size_bytes / plan.threads.min(c.allowed_cpus as u64))
            .min()
            .unwrap_or(0);
        Self {
            last_level_domains: capacities.len(),
            largest_llc_bytes,
            concurrent_llc_bytes,
            largest_l2_bytes,
            shared_l2_bytes_per_worker,
            single_small: plan.single_bytes < 2 * largest_llc_bytes.max(largest_l2_bytes),
            multi_small: plan.multi_bytes.saturating_mul(plan.threads) < 2 * concurrent_llc_bytes
                || plan.multi_bytes < 2 * largest_l2_bytes,
            cache_may_spill: plan.cache_bytes > shared_l2_bytes_per_worker,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darcbench_inventory::cpu::domains::{CacheClass, CacheKind};
    use darcbench_modules::MachineFacts;

    fn plan(mib: u64, threads: usize) -> Plan {
        Plan::for_machine(
            &MachineFacts {
                last_level_cache_bytes: Some(mib << 20),
                l2_cache_bytes: Some(256 << 10),
                available_bytes: Some(16 << 30),
                ..MachineFacts::default()
            },
            threads,
        )
    }

    fn domains(mib: u64, n: usize) -> CacheDomains {
        let l2 = CacheClass {
            level: 2,
            kind: CacheKind::Unified,
            size_bytes: 256 << 10,
            allowed_cpus: 2,
            shared_by: 2,
            domains: n,
        };
        let last = CacheClass {
            level: 3,
            size_bytes: mib << 20,
            ..l2
        };
        CacheDomains {
            l2: vec![l2],
            last_level: vec![last],
        }
    }

    #[test]
    fn at_most_one_domain_warning_and_bounded_evidence_per_cycle() {
        let mut large = domains(32, 1);
        let rows = |base: CacheClass| {
            (0..16)
                .map(|n| CacheClass {
                    size_bytes: u64::MAX / 8192 - 16 + n,
                    allowed_cpus: 128,
                    shared_by: 256,
                    domains: 2,
                    ..base
                })
                .collect()
        };
        large.l2 = rows(large.l2[0]);
        large.last_level = rows(large.last_level[0]);
        for (observed, invalid) in [
            (Some(large), true),
            (Some(domains(32, 2)), false),
            (Some(domains(32, 4)), true),
            (None, true),
        ] {
            let scope = MemoryScope::from_plan(plan(32, 4), observed);
            let mut output = ModuleOutput {
                metrics: vec![],
                warnings: vec![],
                context: Default::default(),
            };
            scope.attach(
                &mut output,
                &darcbench_modules::module::NullReporter::default(),
            );
            assert_eq!(output.warnings.len(), usize::from(invalid));
            assert!(output.warnings.iter().all(|w| w.code.degrades_result()));
            let context = json!(output.context).to_string().len();
            let warning = json!(output.warnings).to_string().len();
            let facts = output.context["cache_domains"].to_string().len();
            assert!(context + 2 * warning + 512 <= 6 * 1024);
            assert!(context + warning + facts + 128 <= 10 * 1024);
        }
    }

    #[test]
    fn four_domains_can_hold_the_entire_nominal_four_llc_working_set() {
        let p = plan(32, 4);
        assert_eq!(p.multi_bytes, 32 << 20);
        assert!(!p.single_contaminated && !p.multi_contaminated);
        let r = CacheReview::assess(p, &domains(32, 4));
        assert_eq!(r.concurrent_llc_bytes, 128 << 20);
        assert!(r.multi_small);
        assert!(!r.single_small && !r.cache_may_spill);
    }

    #[test]
    fn the_worker_limit_caps_simultaneous_domains_without_prorating_their_bytes() {
        let d = domains(45, 2);
        for threads in [1, 2, 4] {
            let p = plan(45, threads);
            assert_eq!(p.multi_bytes * p.threads, 180 << 20);
            let r = CacheReview::assess(p, &d);
            assert_eq!(
                r.concurrent_llc_bytes,
                if threads == 1 { 45 << 20 } else { 90 << 20 }
            );
            assert!(!r.single_small && !r.multi_small && !r.cache_may_spill);
        }
    }

    #[test]
    fn heterogeneous_placement_includes_the_largest_and_smallest_caches() {
        let mut d = domains(32, 3);
        d.last_level[0].domains = 2;
        d.last_level.push(CacheClass {
            domains: 1,
            size_bytes: 96 << 20,
            ..d.last_level[0]
        });
        d.l2[0].domains = 2;
        d.l2.push(CacheClass {
            domains: 1,
            size_bytes: 128 << 10,
            ..d.l2[0]
        });
        let r = CacheReview::assess(plan(32, 2), &d);
        assert_eq!(r.concurrent_llc_bytes, 128 << 20);
        assert_eq!(r.shared_l2_bytes_per_worker, 64 << 10);
        assert!(r.multi_small && r.single_small && r.cache_may_spill);
        assert!(MemoryScope::from_plan(plan(32, 2), None)
            .cache_review
            .is_none());
    }
}
