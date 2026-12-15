//! Detect runtimes that silently ignore resource flags. The probe uses
//! the local pinned image and the same CLI policy as the measured service.

use super::{
    common_args, container_name, sandbox_memory_budget_bytes, ContainerError, Image, Mode, Runtime,
    Sandbox, OWNER_KEY, TASK_LIMIT,
};
use crate::module::{ModuleError, ModuleOutput};
use darcbench_inventory::{ContainerCgroup, ContainerCounters, ContainerLimits};
use darcbench_protocol::metrics::{Warning, WarningCode};
use serde_json::json;

fn probe_args(image: &Image, owner: &str, name: &str) -> Result<Vec<String>, ContainerError> {
    let mut args = common_args(image, owner, name, Mode::Detached);
    args.extend([
        "--read-only".into(),
        "--network".into(),
        "none".into(),
        "--entrypoint".into(),
        "/bin/sleep".into(),
        image.reference()?.into(),
        "90".into(),
    ]);
    Ok(args)
}

impl Runtime<'_> {
    /// Confirm the local runtime can enforce the budget before any service
    /// initializes data. Never put a probe in a startup timing interval.
    pub(crate) fn probe_limits(&self, image: &'static Image) -> Result<(), ContainerError> {
        self.admit_work()?;
        let name = container_name(self.id(), "limits");
        let args = probe_args(image, self.id(), &name)?;
        let probe = Sandbox::start_detached(self, &name, &args, None)?;
        let result = probe.checked_cgroup();
        drop(probe);
        let observed = result.map_err(|error| self.after_cleanup(error))?;
        self.admit_work()?;
        self.session
            .checked_limits
            .set(observed.limits)
            .map_err(|_| ContainerError::UnverifiedLimits)
    }

    pub(super) fn require_limits(&self) -> Result<ContainerLimits, ContainerError> {
        self.admit_work()?;
        self.session
            .checked_limits
            .get()
            .copied()
            .ok_or(ContainerError::UnverifiedLimits)
    }
}

impl Sandbox<'_> {
    /// Include readiness, setup, any clients executed inside this service
    /// and final disclosure. Both inspections are outside metric timers.
    pub(crate) fn record_resources(
        &self,
        role: &'static str,
        output: &mut ModuleOutput,
    ) -> Result<(), ModuleError> {
        let (start, before) = self.service_start.ok_or(ContainerError::UnverifiedLimits)?;
        let after = match self.checked_cgroup() {
            Ok(snapshot) => Some(snapshot.counters),
            Err(error) if self.runtime.is_cancelled() => return Err(error.into()),
            Err(_) => None,
        };
        let interval_us = start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        let services = output
            .context
            .entry("service_cgroups")
            .or_insert_with(|| json!({}));
        let services = services
            .as_object_mut()
            .ok_or_else(|| ModuleError::Workload("invalid service resource context".into()))?;
        services.insert(
            role.into(),
            json!({
                "interval_us": interval_us,
                "before": before,
                "after": after,
            }),
        );
        if let Some(reason) = observation_issue(before, after) {
            output.warnings.push(Warning {
                code: WarningCode::ValidationFailed,
                metric_key: None,
                message: format!("{role} cgroup observation failed. {reason}"),
            });
        }
        Ok(())
    }

    pub(super) fn checked_cgroup(&self) -> Result<ContainerCgroup, ContainerError> {
        let template = format!(
            "{} {{{{index .Config.Labels \"{OWNER_KEY}\"}}}} {{{{.State.Pid}}}}",
            self.runtime.id_template(),
        );
        let output =
            self.runtime
                .control(&["container", "inspect", "--format", &template, &self.id])?;
        let pid = inspected_pid(&output.stdout, &self.id, self.runtime.id())
            .filter(|_| output.succeeded())
            .ok_or(ContainerError::UnverifiedLimits)?;
        let scope =
            ContainerCgroup::read(pid, &self.id).map_err(|_| ContainerError::UnverifiedLimits)?;
        if !scope
            .limits
            .matches_request(sandbox_memory_budget_bytes(), TASK_LIMIT)
            || self
                .runtime
                .session
                .checked_limits
                .get()
                .is_some_and(|before| *before != scope.limits)
        {
            return Err(ContainerError::UnverifiedLimits);
        }
        Ok(scope)
    }
}

fn observation_issue(
    before: ContainerCounters,
    after: Option<ContainerCounters>,
) -> Option<&'static str> {
    let Some(after) = after else {
        return Some("Could not confirm the final limits and counters.");
    };
    if [before, after]
        .iter()
        .any(|s| s.oom_kills.is_some_and(|n| n > 0) || s.pids_max_events.is_some_and(|n| n > 0))
    {
        return Some("The kernel reported an OOM kill or a rejected task creation.");
    }
    // Gauges such as memory.current can fall during normal operation.
    let cumulative = |s: ContainerCounters| {
        [
            s.cpu_usage_us,
            s.cpu_throttled_us,
            s.cpu_throttled_periods,
            s.memory_max_events,
            s.oom_kills,
            s.pids_max_events,
        ]
    };
    if cumulative(before)
        .into_iter()
        .zip(cumulative(after))
        .any(|(first, last)| {
            first.is_some() != last.is_some() || first.zip(last).is_some_and(|(a, b)| b < a)
        })
    {
        return Some("Cumulative counters reset or changed availability.");
    }
    None
}

fn inspected_pid(line: &str, id: &str, owner: &str) -> Option<u32> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != id || words.next()? != owner {
        return None;
    }
    let pid = words.next()?.parse().ok()?;
    (pid > 1 && words.next().is_none()).then_some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::ALLOWED_IMAGES;

    #[test]
    fn the_probe_has_no_network_secrets_or_service_entrypoint() {
        for image in ALLOWED_IMAGES {
            let prefix = common_args(image, "test", "test-name", Mode::Detached);
            let args = probe_args(image, "test", "test-name");
            assert!(
                args.is_ok_and(|args| image.reference().is_ok_and(|reference| {
                    args.starts_with(&prefix)
                        && args[prefix.len()..]
                            == [
                                "--read-only",
                                "--network",
                                "none",
                                "--entrypoint",
                                "/bin/sleep",
                                reference,
                                "90",
                            ]
                }))
            );
        }
    }

    #[test]
    fn pressure_and_partial_windows_are_retained_with_a_warning() {
        let before = ContainerCounters {
            memory_current_bytes: 1_024,
            memory_peak_bytes: Some(2_048),
            memory_max_events: Some(1),
            oom_kills: Some(0),
            pids_max_events: Some(0),
            cpu_usage_us: Some(3),
            cpu_throttled_us: None,
            cpu_throttled_periods: None,
        };
        let after = ContainerCounters {
            memory_current_bytes: 100,
            cpu_usage_us: Some(5),
            ..before
        };
        assert_eq!(observation_issue(before, Some(after)), None);
        assert!(observation_issue(before, None).is_some());
        for changed in [
            ContainerCounters {
                cpu_usage_us: Some(1),
                ..after
            },
            ContainerCounters {
                cpu_usage_us: None,
                ..after
            },
            ContainerCounters {
                cpu_throttled_us: Some(0),
                ..after
            },
            ContainerCounters {
                pids_max_events: Some(1),
                ..after
            },
            ContainerCounters {
                oom_kills: Some(1),
                ..after
            },
        ] {
            assert!(observation_issue(before, Some(changed)).is_some());
        }
    }

    #[test]
    fn inspect_must_match_the_launched_id_and_session_with_one_live_pid() {
        assert_eq!(inspected_pid("abcd owner 21\n", "abcd", "owner"), Some(21));
        for line in [
            "abcd other 21",
            "ab owner 21",
            "abcd owner 0",
            "abcd owner 1",
            "abcd owner 20 21",
            "abcd owner 4294967296",
            "abcd owner",
        ] {
            assert_eq!(inspected_pid(line, "abcd", "owner"), None, "{line}");
        }
    }
}
