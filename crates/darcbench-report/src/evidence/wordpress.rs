//! WordPress 2.0.0 retains individual attempts for the sequential requests
//! and counts every outcome of a separate ten-second capacity window.

use super::contracts::withheld;
use darcbench_protocol::ModuleResult;
use serde::Deserialize;
use serde_json::Value;

const CAPACITY: &str = "origin.capacity";
type Issue = (&'static str, &'static str);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    warmup: bool,
    elapsed_ms: f64,
    status: Option<u16>,
    body_bytes: Option<u64>,
}

impl Attempt {
    fn valid(&self) -> bool {
        self.elapsed_ms.is_finite()
            && self.elapsed_ms >= 0.0
            && match (self.status, self.body_bytes) {
                (None, None) => true,
                (Some(100..=599), Some(n)) => n < 4 * 1024 * 1024 && self.elapsed_ms <= 60_000.0,
                _ => false,
            }
    }

    fn usable(&self) -> bool {
        self.status == Some(200) && self.body_bytes.is_some_and(|n| n >= 20 * 1024)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capacity {
    workers: u64,
    seconds: u64,
    elapsed_us: u64,
    completed: u64,
    errors: u64,
    unfinished: u64,
}

impl Capacity {
    fn matches(&self, module: &ModuleResult) -> bool {
        if !(1..=32).contains(&self.workers)
            || self.seconds != 10
            || self.elapsed_us < 10_000_000
            || self.unfinished > self.workers
            || self
                .completed
                .checked_add(self.errors)
                .and_then(|n| n.checked_add(self.unfinished))
                .is_none()
        {
            return false;
        }
        let majority = self.completed > self.errors + self.unfinished;
        if (self.errors != 0 || !majority) != withheld(module, CAPACITY) {
            return false;
        }
        match module.metric(CAPACITY) {
            Some(metric) => majority && metric.value == self.completed as f64 / 10.0,
            None => !majority,
        }
    }
}

pub(super) fn positions(module: &ModuleResult, key: &str) -> Option<Vec<usize>> {
    check(module).ok()?;
    let attempts = module.context.get("page_attempts")?.get(key)?.as_array()?;
    let mut positions = Vec::new();
    let mut rep = 0;
    for raw in attempts {
        let row = Attempt::deserialize(raw).ok()?;
        if !row.warmup {
            if row.usable() {
                positions.push(rep);
            }
            rep += 1;
        }
    }
    Some(positions)
}

pub(super) fn check(module: &ModuleResult) -> Result<(), Issue> {
    let capacity = module
        .context
        .get("capacity")
        .and_then(|value| Capacity::deserialize(value).ok())
        .filter(|c| c.matches(module))
        .ok_or((CAPACITY, "context.capacity"))?;
    let mut elapsed = capacity.elapsed_us as f64 / 1_000.0;
    let pages = module
        .context
        .get("page_attempts")
        .and_then(Value::as_object)
        .filter(|entries| entries.len() == 4)
        .ok_or(("origin.cold", "context.page_attempts"))?;
    for (key, warmups, repetitions) in [
        ("origin.cold", 0, 1),
        ("origin.warm", 12, 9),
        ("database.archive", 12, 9),
        ("admin.dashboard", 6, 9),
    ] {
        let issue = (key, "context.page_attempts");
        let raw = pages.get(key).and_then(Value::as_array).ok_or(issue)?;
        let metric = module.metric(key);
        if raw.is_empty() && key == "admin.dashboard" && metric.is_none() && withheld(module, key) {
            continue;
        }
        if raw.len() != warmups + repetitions {
            return Err(issue);
        }
        let mut successes = Vec::with_capacity(repetitions);
        let mut failed = false;
        for (i, value) in raw.iter().enumerate() {
            let row = Attempt::deserialize(value).map_err(|_| issue)?;
            if value.as_object().is_none_or(|fields| fields.len() != 4)
                || row.warmup != (i < warmups)
                || !row.valid()
            {
                return Err(issue);
            }
            elapsed += row.elapsed_ms;
            failed |= !row.usable();
            if !row.warmup && row.usable() {
                successes.push(row.elapsed_ms);
            }
        }
        if failed != withheld(module, key) {
            return Err(issue);
        }
        let consistent = match metric {
            Some(m) if repetitions == 1 => successes == [m.value],
            Some(m) => {
                successes.len() >= 5
                    && successes
                        .iter()
                        .copied()
                        .eq(m.samples.iter().map(|s| s.value))
            }
            None => repetitions > 1 && successes.len() < 5,
        };
        if !consistent {
            return Err(issue);
        }
    }
    if elapsed > module.duration_ms + 1.0 {
        return Err((CAPACITY, "context.capacity"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::contract_tests::fixture;
    use darcbench_protocol::metrics::{ModuleStatus, Warning, WarningCode};
    use serde_json::json;

    fn site() -> ModuleResult {
        let mut site = fixture("wordpress.site");
        site.module.version = "2.0.0".into();
        site.duration_ms = 11_000.0;
        let mut pages = serde_json::Map::new();
        for (key, warm, n) in [
            ("origin.cold", 0, 1),
            ("origin.warm", 12, 9),
            ("database.archive", 12, 9),
            ("admin.dashboard", 6, 9),
        ] {
            pages.insert(
                key.into(),
                Value::Array(
                    (0..warm + n)
                        .map(|i| {
                            json!({
                                "warmup":i<warm,"elapsed_ms":10.0,"status":200,"body_bytes":21000
                            })
                        })
                        .collect(),
                ),
            );
        }
        site.context.insert("page_attempts".into(), pages.into());
        site.context.insert("capacity".into(),json!({
            "workers":4,"seconds":10,"elapsed_us":10020000,"completed":100,"errors":0,"unfinished":4,
        }));
        site
    }

    fn withheld_phase(site: &mut ModuleResult, key: &str) {
        site.metrics.retain(|m| m.key != key);
        site.status = ModuleStatus::Degraded;
        site.warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: "Incomplete phase".into(),
            metric_key: Some(key.into()),
        });
    }

    #[test]
    fn only_successes_inside_the_declared_window_enter_the_rate() {
        let original = site();
        assert_eq!(check(&original), Ok(()));
        for (field, value) in [
            ("workers", 3),
            ("workers", 33),
            ("seconds", 11),
            ("elapsed_us", 9_999_999),
            ("elapsed_us", 10_900_000),
            ("completed", 101),
            ("errors", 1),
            ("unfinished", 5),
            ("errors", u64::MAX),
        ] {
            let mut changed = original.clone();
            changed.context["capacity"][field] = json!(value);
            assert!(check(&changed).is_err(), "{field}");
        }
        let mut censored = original;
        censored.context["capacity"]["completed"] = json!(4);
        withheld_phase(&mut censored, CAPACITY);
        assert_eq!(check(&censored), Ok(()));
        censored.context["capacity"]["unfinished"] = json!(3);
        assert!(check(&censored).is_err());
    }

    #[test]
    fn measured_page_positions_exclude_warmups_and_skip_the_failed_request() {
        let mut m = site();
        m.status = ModuleStatus::Degraded;
        let key = "origin.warm";
        crate::evidence::io_tests::warn(&mut m, Some(key), WarningCode::ValidationFailed);
        m.context["page_attempts"][key][0]["status"] = json!(502);
        m.context["page_attempts"][key][14]["status"] = json!(503);
        let Some(metric) = m.metrics.iter_mut().find(|k| k.key == key) else {
            panic!("missing page")
        };
        metric.samples.pop();
        let Some(summary) = darcbench_protocol::stats::summarize(&[10.0; 8]) else {
            panic!("invalid page times")
        };
        metric.summary = summary;
        assert!(check(&m).is_ok());
        let b = crate::evidence::io_tests::quick_bundle(m);
        let diagnostics = crate::reliability::performance_diagnostics(&b);
        let Some(d) = diagnostics.metrics.iter().find(|d| d.key.ends_with(key)) else {
            panic!("missing diagnostic")
        };
        assert_eq!(
            (d.failed_samples, d.unlocated_failures, d.observations),
            (1, 0, 8)
        );
    }

    #[test]
    fn validate_attempt_order_sizes_and_durations_even_for_withheld_pages() {
        let original = site();
        for (field, value) in [
            ("warmup", json!(true)),
            ("status", json!(302)),
            ("body_bytes", json!(20479)),
            ("elapsed_ms", json!(9.0)),
        ] {
            let mut changed = original.clone();
            changed.context["page_attempts"]["database.archive"][12][field] = value;
            assert!(check(&changed).is_err(), "{field}");
        }
        let mut changed = original;
        withheld_phase(&mut changed, "admin.dashboard");
        assert!(check(&changed).is_err());
        for i in 6..11 {
            changed.context["page_attempts"]["admin.dashboard"][i]["status"] = json!(503);
        }
        assert_eq!(check(&changed), Ok(()));
        changed.context["page_attempts"]["admin.dashboard"] = json!([]);
        assert_eq!(check(&changed), Ok(()));
        changed.context["page_attempts"]["origin.cold"][0]["body_bytes"] = json!(20479);
        assert!(check(&changed).is_err());
    }
}
