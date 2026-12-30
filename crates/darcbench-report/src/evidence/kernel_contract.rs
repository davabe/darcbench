//! Exact revisions for the signed CPU and memory workload-profile contracts.
//! The summary, replay and preflight must agree on which facts are mandatory.
//! Reusing a contract also freezes its preflight time and evidence forecast.
//! Earlier producers and unrecognised versions do not inherit these checks.

use darcbench_protocol::ModuleRef;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KernelContract {
    Timed,
    FixedWorkers,
    ConfirmedProbes,
    CpuDispatch,
    CacheDomains,
    EvidenceReserve,
}

impl KernelContract {
    pub(super) fn lookup(id: &str, version: &str) -> Option<Self> {
        Some(match (id, version) {
            ("cpu.mixed", "1.1.1") | ("memory.bandwidth", "3.0.0") => Self::Timed,
            ("cpu.mixed", "1.1.2") | ("memory.bandwidth", "3.0.1") => Self::FixedWorkers,
            ("cpu.mixed", "1.2.0") | ("memory.bandwidth", "3.1.0" | "3.1.1") => {
                Self::ConfirmedProbes
            }
            ("cpu.mixed", "1.2.1" | "2.0.0" | "3.0.0" | "4.0.0") => Self::CpuDispatch,
            ("memory.bandwidth", "3.1.2") => Self::CacheDomains,
            ("memory.bandwidth", "4.0.0") => Self::EvidenceReserve,
            _ => return None,
        })
    }

    pub(crate) fn of(module: &ModuleRef) -> Option<Self> {
        Self::lookup(module.id.as_str(), &module.version)
    }

    pub(super) fn fixed(self) -> bool {
        self != Self::Timed
    }

    pub(super) fn confirmed(self) -> bool {
        !matches!(self, Self::Timed | Self::FixedWorkers)
    }

    pub(crate) fn domains(self) -> bool {
        matches!(self, Self::CacheDomains | Self::EvidenceReserve)
    }

    pub(super) fn cpu_keys(self) -> &'static [&'static str] {
        const KEYS: &[&str] = &[
            "module.version",
            "platform.architecture",
            "agent.build_target",
            "threads",
            "calibration_policy",
            "isa_dispatch",
        ];
        match self {
            Self::CpuDispatch => KEYS,
            Self::ConfirmedProbes => &KEYS[..5],
            _ => &KEYS[..4],
        }
    }

    pub(super) fn memory_keys(self) -> &'static [&'static str] {
        const KEYS: &[&str] = &[
            "module.version",
            "platform.architecture",
            "agent.build_target",
            "threads",
            "plan.single_bytes",
            "plan.multi_bytes_per_thread",
            "plan.llc_bytes",
            "plan.cache_bytes",
            "plan.llc_assumed",
            "plan.l2_assumed",
            "plan.l2_bytes",
            "calibration_policy",
            "cache_domains",
        ];
        match self {
            Self::Timed => &KEYS[..10],
            Self::FixedWorkers => &KEYS[..11],
            Self::ConfirmedProbes => &KEYS[..12],
            _ => KEYS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::KernelContract::{self, *};
    use crate::evidence::{
        comparability_keys, confirmed_kernel, io_tests::result, stream, workers,
    };
    use darcbench_protocol::Profile;

    #[test]
    fn historical_kernels_bind_summary_and_stream_to_the_same_evidence() {
        for (id, versions, contract, facts) in [
            ("cpu.mixed", &["1.1.1"][..], Timed, 4),
            ("cpu.mixed", &["1.1.2"], FixedWorkers, 4),
            ("cpu.mixed", &["1.2.0"], ConfirmedProbes, 5),
            (
                "cpu.mixed",
                &["1.2.1", "2.0.0", "3.0.0", "4.0.0"],
                CpuDispatch,
                6,
            ),
            ("memory.bandwidth", &["3.0.0"], Timed, 10),
            ("memory.bandwidth", &["3.0.1"], FixedWorkers, 11),
            ("memory.bandwidth", &["3.1.0", "3.1.1"], ConfirmedProbes, 12),
            ("memory.bandwidth", &["3.1.2"], CacheDomains, 13),
            ("memory.bandwidth", &["4.0.0"], EvidenceReserve, 13),
        ] {
            for &version in versions {
                let m = result(id, version);
                assert_eq!(KernelContract::of(&m.module), Some(contract));
                let keys = comparability_keys(id, version).unwrap_or_default();
                assert_eq!(keys.len(), facts);
                assert_eq!(keys.contains(&"cache_domains"), contract.domains());
                assert_eq!(keys.contains(&"calibration_policy"), confirmed_kernel(&m));
                assert_eq!(
                    workers::fixed(&m),
                    !matches!(
                        (id, version),
                        ("cpu.mixed", "1.1.1") | ("memory.bandwidth", "3.0.0")
                    )
                );
                let shapes = if id == "cpu.mixed" { 10 } else { 13 };
                assert_eq!(stream::limit(&m, Profile::Quick), Some(6 * shapes));
                assert_eq!(stream::limit(&m, Profile::Standard), Some(16 * shapes));
            }
        }
    }

    #[test]
    fn earlier_and_unlisted_versions_never_inherit_a_newer_contract() {
        for (id, versions) in [
            (
                "cpu.mixed",
                ["1.1.0", "3.1.2", "3.0.1", "4.0.0-extra", "5.0.0"],
            ),
            (
                "memory.bandwidth",
                ["2.0.1", "1.2.0", "3.1.3", "4.0.0-extra", "5.0.0"],
            ),
        ] {
            for version in versions {
                let m = result(id, version);
                assert_eq!(KernelContract::of(&m.module), None);
                assert_eq!(comparability_keys(id, version), None);
                assert_eq!(stream::limit(&m, Profile::Quick), None);
                assert!(!workers::fixed(&m));
                assert!(!confirmed_kernel(&m));
            }
        }
    }
}
