//! Partial work can explain an interruption. Never turn these observations
//! into metrics or copy command output, paths or arbitrary context keys.

use super::{cache, deployment, network, oltp};
use crate::Bundle;
use darcbench_protocol::{metrics::ModuleStatus, ModuleResult};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InterruptedAttempt {
    pub cycle: u32,
    pub status: ModuleStatus,
    #[serde(flatten)]
    pub detail: InterruptedDetail,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "module")]
pub enum InterruptedDetail {
    #[serde(rename = "database.oltp")]
    Postgres {
        stop: Option<PgbenchStop>,
        phases: Vec<PgbenchPhase>,
    },
    #[serde(rename = "database.cache")]
    Cache {
        rate_windows: usize,
        latency_probe: bool,
    },
    #[serde(rename = "deployment.container")]
    Deployment {
        builds: usize,
        save: bool,
        load: bool,
        starts: usize,
        health_attempts: usize,
    },
    #[serde(rename = "network.transfer")]
    Network {
        bytes_spent: u64,
        ceiling_bytes: u64,
        refused_status: Option<u16>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PgbenchPhase {
    pub key: &'static str,
    pub transactions: u64,
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PgbenchStop {
    pub stage: &'static str,
    pub exit: Option<u8>,
    pub no_space_reported: bool,
}

const PHASES: [&str; 4] = [
    "read.tps",
    "write.tps",
    "read.latency_mean",
    "write.latency_mean",
];

// The message is a signed claim. Accept only the producer's exact format,
// even on otherwise valid recordings. Older and unknown messages stay out.
fn pgbench_stop(message: &str, after: usize) -> Option<PgbenchStop> {
    let (stage, text) = if let Some(text) =
        message.strip_prefix("precondition not met: pgbench stopped during dataset setup (")
    {
        if after != 0 {
            return None;
        }
        ("dataset setup", text)
    } else {
        let (key, text) = message
            .strip_prefix("workload failed: pgbench stopped during ")?
            .split_once(" (")?;
        (*PHASES.get(after..)?.iter().find(|&&k| k == key)?, text)
    };
    let (code, suffix) = text.split_once(").")?;
    let no_space_reported = match suffix {
        "" => false,
        " pgbench reported no space left on device." => true,
        _ => return None,
    };
    let exit = if code == "no exit code" {
        None
    } else {
        let raw = code.strip_prefix("exit ")?;
        let n: u8 = raw.parse().ok()?;
        if n.to_string() != raw || (n == 0 && !no_space_reported) {
            return None;
        }
        Some(n)
    };
    Some(PgbenchStop {
        stage,
        exit,
        no_space_reported,
    })
}

fn postgres(module: &ModuleResult) -> Option<InterruptedDetail> {
    if !oltp::partial_consistent(module) {
        return None;
    }
    let mut phases = Vec::new();
    let mut after = 0;
    if let Some(summary) = module.context.get("pgbench_partial") {
        for (i, key) in PHASES.into_iter().enumerate() {
            if let Some(item) = summary.get(key) {
                let field = if key.ends_with(".tps") {
                    "tps"
                } else {
                    "latency_mean_ms"
                };
                phases.push(PgbenchPhase {
                    key,
                    transactions: item["transactions"].as_u64()?,
                    value: item[field].as_f64()?,
                });
                after = i + 1;
            }
        }
    }
    let stop = module
        .error
        .as_deref()
        .filter(|_| module.status == ModuleStatus::Failed)
        .and_then(|message| pgbench_stop(message, after));
    (stop.is_some() || !phases.is_empty()).then_some(InterruptedDetail::Postgres { stop, phases })
}

fn derive(m: &ModuleResult) -> Option<InterruptedAttempt> {
    if !matches!(m.status, ModuleStatus::Failed | ModuleStatus::Cancelled) || !m.metrics.is_empty()
    {
        return None;
    }
    let detail = match (m.module.id.as_str(), m.module.version.as_str()) {
        ("database.oltp", "2.1.0") => postgres(m)?,
        ("database.cache", "2.2.0") if cache::consistent(m) => {
            let trace = m.context.get("cache_trace")?;
            InterruptedDetail::Cache {
                rate_windows: trace["phases"].as_array()?.len(),
                latency_probe: !trace["probe"].is_null(),
            }
        }
        ("deployment.container", "3.1.0") if deployment::consistent(m) => {
            let trace = m.context.get("deployment_trace")?;
            InterruptedDetail::Deployment {
                builds: trace["builds"].as_array()?.len(),
                save: !trace["save"].is_null(),
                load: !trace["load"].is_null(),
                starts: trace["startup"].as_array()?.len(),
                health_attempts: trace["health"].as_array()?.len(),
            }
        }
        ("network.transfer", "4.0.0" | "4.0.1") if network::partial_consistent(m) => {
            let data = m.context.get("transfer_partial")?;
            InterruptedDetail::Network {
                bytes_spent: data["bytes_spent"].as_u64()?,
                ceiling_bytes: data["ceiling_bytes"].as_u64()?,
                refused_status: data["refused_status"].as_u64().map(|v| v as u16),
            }
        }
        _ => return None,
    };
    Some(InterruptedAttempt {
        cycle: m.cycle,
        status: m.status,
        detail,
    })
}

/// Only recognised diagnostic records. A missing record cannot establish
/// that the service did no work or the network consumed zero bytes.
pub fn interrupted_attempts(bundle: &Bundle) -> Vec<InterruptedAttempt> {
    bundle.modules.iter().filter_map(derive).collect()
}

impl InterruptedAttempt {
    /// Use only fixed labels and validated numbers in both terminal and HTML.
    pub fn lines(&self) -> Vec<String> {
        let yes = |v: bool| if v { "yes" } else { "no" };
        match &self.detail {
            InterruptedDetail::Network { bytes_spent, ceiling_bytes, refused_status } => {
                let mut lines = vec![format!("HTTP response budget used {bytes_spent} of {ceiling_bytes} bytes")];
                if let Some(code) = refused_status {
                    lines.push(format!("Rejected HTTP response {code}"));
                }
                lines
            }
            InterruptedDetail::Deployment { builds, save, load, starts, health_attempts } => vec![
                format!("Deployment attempts recorded. Builds {builds}, starts {starts}, health checks {health_attempts}"),
                format!("Archive operations recorded. Save {}, load {}", yes(*save), yes(*load)),
            ],
            InterruptedDetail::Cache { rate_windows, latency_probe } => vec![
                format!("Cache rate windows recorded {rate_windows}/4. Latency probe recorded {}", yes(*latency_probe)),
            ],
            InterruptedDetail::Postgres { stop, phases } => {
                let mut lines = Vec::new();
                if let Some(reason) = stop {
                    let code = reason.exit.map_or_else(|| "no exit code".to_string(), |v| format!("exit {v}"));
                    let space = if reason.no_space_reported { " No space left on device reported." } else { "" };
                    lines.push(format!("pgbench stopped during {} ({code}).{space}", reason.stage));
                }
                for p in phases {
                    let unit = if p.key.ends_with(".tps") { "tx/s" } else { "ms" };
                    let value = if (0.001..1e9).contains(&p.value) {
                        format!("{:.3}", p.value)
                    } else {
                        format!("{:.3e}", p.value)
                    };
                    lines.push(format!("pgbench {}   {} transactions, {value} {unit}", p.key, p.transactions));
                }
                lines
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::evidence::io_tests::result;
    use darcbench_protocol::{cache::CacheTrace, deployment::DeploymentTrace};
    use serde_json::json;

    #[test]
    fn only_the_producers_canonical_failure_label_is_recognised() {
        let message = "workload failed: pgbench stopped during write.tps (exit 2). pgbench reported no space left on device.";
        let info = pgbench_stop(message, 1).unwrap();
        assert_eq!(info.stage, "write.tps");
        assert_eq!(info.exit, Some(2));
        assert!(info.no_space_reported);
        assert_eq!(pgbench_stop(message, 2), None);
        for altered in [
            message.replace("2", "02"),
            message.replace("2", "+2"),
            message.replace("2", "256"),
            message.replace("write.tps", "private-path"),
            message.replace("pgbench reported", "another message"),
            message.replace("workload failed", "precondition not met"),
            format!("{message}\n"),
        ] {
            assert!(pgbench_stop(&altered, 0).is_none());
        }
        let setup = "precondition not met: pgbench stopped during dataset setup (no exit code).";
        let notice = pgbench_stop(setup, 0).unwrap();
        assert!(notice.exit.is_none());
        assert!(!notice.no_space_reported);
        assert!(pgbench_stop(setup, 1).is_none());
        let mut pg = result("database.oltp", "2.1.0");
        pg.status = ModuleStatus::Failed;
        pg.error = Some(setup.into());
        assert!(derive(&pg).unwrap().lines()[0].contains("dataset setup"));
        pg.error = Some("private".into());
        assert_eq!(derive(&pg), None);
        pg.error = Some(message.into());
        pg.status = ModuleStatus::Cancelled;
        assert_eq!(derive(&pg), None);
    }

    #[test]
    fn interruption_only_projects_bounded_protocol_fields() {
        let mut net = result("network.transfer", "4.0.1");
        net.error = Some("private-path".into());
        net.context.insert("transfer_partial".into(), json!({
            "bytes_spent": 347, "refused_status": 429, "ceiling_bytes": 536870912, "host": "private-name",
        }));
        assert_eq!(derive(&net), None);
        net.cycle = 12;
        net.status = ModuleStatus::Failed;
        let row = derive(&net).unwrap();
        assert_eq!(row.cycle, 12);
        assert_eq!(row.lines()[1], "Rejected HTTP response 429");
        let projected = serde_json::to_value(row).unwrap();
        assert_eq!(projected["module"], "network.transfer");
        assert_eq!(projected["bytes_spent"], 347);
        assert!(!projected.to_string().contains("private"));
        net.context["transfer_partial"]["refused_status"] = json!(200);
        assert_eq!(derive(&net), None);
        net.context["transfer_partial"]["refused_status"] = json!(null);
        assert_eq!(derive(&net).unwrap().lines().len(), 1);
        net.module.version = "3.0.0".into();
        assert_eq!(derive(&net), None);
    }

    #[test]
    fn an_empty_recorded_prefix_is_distinct_from_a_missing_trace() {
        for (id, version, field, trace, label) in [
            (
                "database.cache",
                "2.2.0",
                "cache_trace",
                json!(CacheTrace::default()),
                "0/4",
            ),
            (
                "deployment.container",
                "3.1.0",
                "deployment_trace",
                json!(DeploymentTrace::default()),
                "starts 0",
            ),
        ] {
            let mut m = result(id, version);
            m.status = ModuleStatus::Cancelled;
            assert_eq!(derive(&m), None);
            m.context.insert(field.into(), trace);
            let row = derive(&m).unwrap();
            assert_eq!(row.status, ModuleStatus::Cancelled);
            assert!(row.lines()[0].contains(label));
            m.context[field]["extra"] = json!("private");
            assert_eq!(derive(&m), None);
        }
    }
}
