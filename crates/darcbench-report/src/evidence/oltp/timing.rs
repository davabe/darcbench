//! Attribute observed scheduled latency to dispatch lag and time after
//! dispatch. Neither interval isolates the database. No adjustment to
//! throughput, latency, the score or the saturation rule is made here.

use super::{check_with, Phase, LAG_TOLERANCE_MS, SCHEDULED_CLIENTS};
use darcbench_protocol::{metrics::ModuleStatus, ModuleResult};
use serde::Serialize;

/// Sums over the same transactions, in integer microseconds. A sum of
/// latencies from concurrent clients is not elapsed wall time.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PgbenchTiming {
    pub phase: &'static str,
    pub clients: u64,
    pub offered_tps: u64,
    pub transactions: usize,
    pub scheduled_us: u64,
    pub lag_us: u64,
    pub after_dispatch_us: u64,
    /// The recorded (rounded) value used to compare against the tolerance.
    pub reported_lag_ms: f64,
    pub tolerance_ms: f64,
    pub generator_saturated: bool,
    pub p95: Option<PgbenchP95>,
}

/// Three distinct nearest ranks. Percentiles do not add.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PgbenchP95 {
    pub scheduled_us: u64,
    pub lag_us: u64,
    pub after_dispatch_us: u64,
}

impl PgbenchTiming {
    /// Even with continuously busy clients, a sustained target of R tx/s
    /// leaves C/R seconds per transaction on average across C clients.
    /// This is a capacity constraint, not a per-transaction deadline.
    pub fn client_budget_ms(&self) -> f64 {
        1000.0 * self.clients as f64 / self.offered_tps as f64
    }

    pub fn lag_share(&self) -> f64 {
        self.lag_us as f64 / self.scheduled_us as f64
    }

    pub fn mean_scheduled_ms(&self) -> f64 {
        self.scheduled_us as f64 / (self.transactions as f64 * 1000.0)
    }

    pub fn mean_lag_ms(&self) -> f64 {
        self.lag_us as f64 / (self.transactions as f64 * 1000.0)
    }

    pub fn mean_after_dispatch_ms(&self) -> f64 {
        self.after_dispatch_us as f64 / (self.transactions as f64 * 1000.0)
    }

    // The verifier already enforced four active clients, exact row counts,
    // 0 <= lag <= latency <= 300 s and at most 8192 rows. Even the maximum
    // possible sum fits exactly in the browser's integer range.
    fn from_checked(phase: &'static str, input: &Phase, sorted: &[u64], lag_ms: f64) -> Self {
        let transactions = sorted.len();
        let scheduled_us = sorted.iter().sum();
        let lag_us = input.trace.rows.iter().map(|r| r[3]).sum();
        let p95 = (transactions >= 20).then(|| {
            let index = transactions - 1 - transactions / 20;
            let rank = |column: fn(&[u64; 4]) -> u64| {
                let mut data: Vec<_> = input.trace.rows.iter().map(column).collect();
                *data.select_nth_unstable(index).1
            };
            PgbenchP95 {
                scheduled_us: sorted[index],
                lag_us: rank(|r| r[3]),
                // Subtract within each transaction *before* ranking.
                after_dispatch_us: rank(|r| r[2] - r[3]),
            }
        });
        Self {
            phase,
            clients: SCHEDULED_CLIENTS,
            offered_tps: input.offered_tps,
            transactions,
            scheduled_us,
            lag_us,
            after_dispatch_us: scheduled_us - lag_us,
            reported_lag_ms: lag_ms,
            tolerance_ms: LAG_TOLERANCE_MS,
            generator_saturated: lag_ms > LAG_TOLERANCE_MS,
            p95,
        }
    }
}

/// Return only latency phases that passed the module's independent trace
/// and metric reconstruction. A withheld phase has no timing distribution.
/// A contradictory second phase discards the first projection as well.
pub fn pgbench_timing_diagnostics(module: &ModuleResult) -> Vec<PgbenchTiming> {
    if module.module.id.as_str() != "database.oltp"
        || !matches!(module.module.version.as_str(), "2.0.0" | "2.1.0")
        || !matches!(
            module.status,
            ModuleStatus::Completed | ModuleStatus::Degraded
        )
        || module.error.is_some()
        || module.context.contains_key("pgbench_partial")
    {
        return vec![];
    }
    let mut rows = Vec::new();
    let result = check_with(module, |name, phase, sorted| {
        if let Some(lag) = phase.summary.schedule_lag_ms {
            rows.push(PgbenchTiming::from_checked(name, phase, sorted, lag));
        }
    });
    if result.is_ok() {
        rows
    } else {
        vec![]
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::evidence::io_tests::{constant, result, warn};
    use darcbench_protocol::metrics::WarningCode;
    use serde_json::json;

    fn fixture(version: &str) -> ModuleResult {
        let mut m = result("database.oltp", version);
        m.context.insert("workload_version".into(), json!(version));
        m.context.insert("scale_factor".into(), json!("10"));
        m.context.insert(
            "latency_sampling".into(),
            json!("pgbench17_scheduled_us_nearest_rank_v1"),
        );
        for (label, read) in [("read", true), ("write", false)] {
            let common = json!({
                "select_only": read, "scale":10,"simple_protocol":true,"clients":8,"threads":8,
                "max_tries":1,"duration_s":20,"truncated":false,"scheduled":false,
                "max_lag_ms":null,"tps":1000.0,"latency_mean_ms":8.0,"latency_stddev_ms":null,
                "schedule_lag_ms":null,"transactions":20000,"failed":0,"aborted_clients":0
            });
            let tps = format!("{label}.tps");
            m.context.insert(format!("{tps}.phase"), common.clone());
            m.metrics.push(constant(&tps, "tx/s", 1000., 1.0, false));
            let mut summary = common;
            summary["clients"] = json!(4);
            summary["threads"] = json!(4);
            summary["scheduled"] = json!(true);
            summary["transactions"] = json!(100);
            summary["tps"] = json!(5.);
            summary["latency_mean_ms"] = json!(12.);
            summary["latency_stddev_ms"] = json!(0.);
            summary["schedule_lag_ms"] = if read { json!(5.) } else { json!(5.001) };
            summary["max_lag_ms"] = if read { json!(10.) } else { json!(5.001) };
            let rows: Vec<_> = (0..100)
                .map(|i| {
                    let lag = if !read {
                        5001
                    } else if i < 50 {
                        0
                    } else {
                        10000
                    };
                    [i % 4, i / 4 + 1, 12000, lag]
                })
                .collect();
            let mean = format!("{label}.latency_mean");
            m.context.insert(
                format!("{mean}.phase"),
                json!({
                     "offered_tps":200,"summary":summary,"trace":{"complete":true,"rows":rows}
                }),
            );
            for suffix in ["mean", "estimated_p95", "p50", "p95", "p99"] {
                m.metrics.push(constant(
                    &format!("{label}.latency_{suffix}"),
                    "ms",
                    12.,
                    1.0,
                    false,
                ));
            }
            if !read {
                warn(&mut m, Some(&mean), WarningCode::GeneratorSaturated);
            }
        }
        m
    }

    #[test]
    fn pair_transactions_before_ranking_and_keep_the_exact_tolerance() {
        for version in ["2.0.0", "2.1.0"] {
            let m = fixture(version);
            let rows = pgbench_timing_diagnostics(&m);
            assert_eq!(rows.len(), 2);
            let read = &rows[0];
            assert_eq!(read.phase, "read");
            assert_eq!(read.clients, 4);
            assert_eq!(read.client_budget_ms(), 20.0);
            assert_eq!(read.transactions, 100);
            assert_eq!(read.scheduled_us, 1_200_000);
            assert_eq!(read.lag_us, 500_000);
            assert_eq!(read.after_dispatch_us, 700_000);
            assert_eq!(read.lag_share(), 5. / 12.);
            assert_eq!(read.mean_scheduled_ms(), 12.);
            assert_eq!(read.mean_after_dispatch_ms(), 7.);
            assert!(!read.generator_saturated);
            // Each distribution has a different ordering. Subtracting
            // p95(lag) from p95(scheduled) would give 2 ms instead of 12.
            assert_eq!(
                read.p95,
                Some(PgbenchP95 {
                    scheduled_us: 12000,
                    lag_us: 10000,
                    after_dispatch_us: 12000
                })
            );
            assert_eq!(rows[1].phase, "write");
            assert!(rows[1].generator_saturated);
            assert_eq!(rows[1].after_dispatch_us, 699900);
        }
    }

    #[test]
    fn classify_from_the_reported_rounded_lag_and_reject_a_contradictory_disclosure() {
        let mut m = fixture("2.1.0");
        let phase = m.context.get_mut("read.latency_mean.phase").unwrap();
        phase["trace"]["rows"][0][3] = json!(40);
        let rows = pgbench_timing_diagnostics(&m);
        assert_eq!(rows[0].lag_us, 500040);
        assert!(!rows[0].generator_saturated);
        m.warnings.clear();
        assert!(pgbench_timing_diagnostics(&m).is_empty());
    }

    #[test]
    fn do_not_explain_incomplete_unknown_or_contradictory_evidence() {
        assert!(pgbench_timing_diagnostics(&fixture("1.0.2")).is_empty());
        for status in [
            ModuleStatus::Failed,
            ModuleStatus::Skipped,
            ModuleStatus::Cancelled,
        ] {
            let mut m = fixture("2.1.0");
            m.status = status;
            assert!(pgbench_timing_diagnostics(&m).is_empty());
        }
        for (path, value) in [
            ("/trace/complete", json!(false)),
            ("/trace/rows/0/1", json!(2)),
            ("/trace/rows/3/3", json!(12001)),
            ("/offered_tps", json!(100)),
            ("/summary/transactions", json!(99)),
            ("/summary/schedule_lag_ms", json!(4.999)),
            ("/summary/failed", json!(1)),
        ] {
            let mut m = fixture("2.1.0");
            *m.context
                .get_mut("write.latency_mean.phase")
                .unwrap()
                .pointer_mut(path)
                .unwrap() = value;
            assert!(pgbench_timing_diagnostics(&m).is_empty(), "{path}");
        }
        let mut m = fixture("2.1.0");
        m.metrics.last_mut().unwrap().value += 1.0;
        assert!(pgbench_timing_diagnostics(&m).is_empty());
    }

    #[test]
    fn never_manufacture_a_tail_below_the_sample_floor() {
        for n in [4, 19, 20, 99, 100] {
            let mut m = fixture("2.1.0");
            let phase = m.context.get_mut("write.latency_mean.phase").unwrap();
            phase["trace"]["rows"].as_array_mut().unwrap().truncate(n);
            phase["summary"]["transactions"] = json!(n);
            for (p, minimum) in [(95, 20), (99, 100)] {
                if n < minimum {
                    let key = format!("write.latency_p{p}");
                    m.metrics.retain(|x| x.key != key);
                    warn(&mut m, Some(&key), WarningCode::ValidationFailed);
                }
            }
            let rows = pgbench_timing_diagnostics(&m);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].p95.is_some(), n >= 20);
        }
    }
}
