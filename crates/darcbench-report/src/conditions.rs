//! Bounded summaries of run metadata. Signed guard and stop messages may
//! contain untrusted prose. Only exact, known messages get specific labels.
//! A missing disclosure is never proof that a guard was active.

use crate::RunRecord;
use darcbench_protocol::Profile;
use serde::Serialize;
use std::collections::BTreeSet;

// Keep the signed strings stable. Historical agents may use other wording.
pub const EXTERNAL_LOAD: &str =
    "The external load ceiling is unavailable. Container scope, CPU affinity or a \
     cgroup quota can make system activity an unreliable indicator of contention.";
pub const CONTAINER_LOAD: &str =
    "The runtime load ceiling was suspended for container workloads. CPU intervals \
     overlapping those workloads cannot distinguish their cost from other activity.";
pub const INTERPRETER_CPU: &str =
    "Live interpreter CPU accounting was incomplete. Residual CPU is unavailable across affected intervals.";
pub const MD_RAID: &str =
    "The Linux software RAID guard requires idle arrays with complete visibility at preflight.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardLimit {
    ExternalLoad,
    ContainerLoad,
    InterpreterCpu,
    MdRaid,
    Other,
}

impl GuardLimit {
    fn recorded(s: &str) -> Self {
        match s {
            EXTERNAL_LOAD => Self::ExternalLoad,
            CONTAINER_LOAD => Self::ContainerLoad,
            INTERPRETER_CPU => Self::InterpreterCpu,
            MD_RAID => Self::MdRaid,
            _ => Self::Other,
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::ExternalLoad => "External load ceiling unavailable for this CPU scope",
            Self::ContainerLoad => "Load ceiling suspended during container workloads",
            Self::InterpreterCpu => "Interpreter CPU accounting incomplete",
            Self::MdRaid => "Linux software RAID monitoring unavailable",
            Self::Other => "Other guard limitation recorded in the HTML report",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopNotice {
    WriteAllowance,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunConditions {
    pub workload_profile: Option<Profile>,
    pub cycle_target_minutes: Option<u32>,
    pub duration_ms: u64,
    pub guard_messages: usize,
    pub guard_limits: BTreeSet<GuardLimit>,
    pub stop_notice: Option<StopNotice>,
}

impl RunRecord {
    pub fn conditions(&self) -> RunConditions {
        RunConditions {
            workload_profile: self.workload_profile,
            cycle_target_minutes: self.cycle_target_minutes,
            duration_ms: self.duration_ms,
            guard_messages: self.guards_not_enforced.len(),
            guard_limits: self
                .guards_not_enforced
                .iter()
                .map(|s| GuardLimit::recorded(s))
                .collect(),
            stop_notice: self.stopped_because.as_ref().map(|_| {
                if crate::evidence::completed_at_write_allowance(self) {
                    StopNotice::WriteAllowance
                } else {
                    StopNotice::Other
                }
            }),
        }
    }
}

impl RunConditions {
    /// Compare the signed run timer with the request. It includes setup
    /// and finalization, so this difference cannot identify the stop cause.
    pub fn target_summary(&self) -> Option<String> {
        let minutes = self.cycle_target_minutes?;
        let target = u64::from(minutes) * 60_000;
        let elapsed = self.duration_ms;
        let delta = elapsed.abs_diff(target);
        let detail = match elapsed.cmp(&target) {
            std::cmp::Ordering::Equal => "matched to the millisecond".into(),
            direction => {
                let relative = if direction.is_lt() { "below" } else { "above" };
                format!("{}.{:03} s {relative} target", delta / 1000, delta % 1000)
            }
        };
        Some(format!("{minutes} min requested, {detail}"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::evidence::{contract_tests::cpu_fixture, io_tests::quick_bundle};

    #[test]
    fn only_exact_guard_messages_get_specific_names() {
        let mut r = quick_bundle(cpu_fixture("4.0.0")).run;
        r.guards_not_enforced.clear();
        r.stopped_because = None;
        r.state = darcbench_protocol::RunState::Completed;
        assert!(r.conditions().guard_limits.is_empty());
        r.guards_not_enforced = vec![
            EXTERNAL_LOAD.into(),
            EXTERNAL_LOAD.into(),
            CONTAINER_LOAD.into(),
            INTERPRETER_CPU.into(),
            MD_RAID.into(),
            format!("{EXTERNAL_LOAD}\nPRIVATE"),
            "\u{1b}PRIVATE".into(),
        ];
        let c = r.conditions();
        assert_eq!(c.guard_messages, 7);
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(
            json["guard_limits"],
            serde_json::json!([
                "external_load",
                "container_load",
                "interpreter_cpu",
                "md_raid",
                "other"
            ])
        );
        assert!(!json.to_string().contains("PRIVATE"));
        assert_eq!(c.stop_notice, None);
        r.stopped_because = Some(crate::bundle::WRITE_ALLOWANCE_SPENT.into());
        assert_eq!(r.conditions().stop_notice, Some(StopNotice::Other));
        r.modules[0].id = darcbench_protocol::ModuleId::new("storage.mixed").unwrap();
        assert_eq!(r.conditions().stop_notice, Some(StopNotice::WriteAllowance));
        r.state = darcbench_protocol::RunState::Cancelled;
        assert_eq!(r.conditions().stop_notice, Some(StopNotice::Other));
    }

    #[test]
    fn target_and_recorded_time_are_distinct_even_at_one_millisecond() {
        let mut r = quick_bundle(cpu_fixture("4.0.0")).run;
        assert!(r.conditions().target_summary().is_none());
        r.cycle_target_minutes = Some(3);
        for (ms, expected) in [
            (168_447, "11.553 s below target"),
            (179_999, "0.001 s below target"),
            (180_000, "matched to the millisecond"),
            (180_001, "0.001 s above target"),
            (u64::MAX, "18446744073709371.615 s above target"),
        ] {
            r.duration_ms = ms;
            assert_eq!(
                r.conditions().target_summary(),
                Some(format!("3 min requested, {expected}"))
            );
        }
    }
}
