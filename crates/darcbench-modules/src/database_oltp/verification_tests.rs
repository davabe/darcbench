//! Round-trip the producer through the offline verifier. Synthetic timings
//! exercise indexing, missing data and scheduling decisions independently.

#![allow(clippy::unwrap_used)]

use super::*;
use darcbench_protocol::{metrics::ModuleStatus, Profile};
use darcbench_report::{validate_bundle, Bundle};
use serde_json::json;

pub(super) fn bundle(output: ModuleOutput) -> Bundle {
    // Borrow the envelope only. No signature or original measurements.
    let mut bundle: Bundle = serde_json::from_str(include_str!(
        "../../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
    ))
    .unwrap();
    bundle.signature = None;
    bundle.run.profile = Profile::Custom;
    bundle.run.workload_profile = Some(Profile::Quick);
    bundle.run.environment_digest = bundle.environment.performance_digest();
    bundle.run.duration_ms = 100_000;
    bundle.modules.truncate(1);
    let module = &mut bundle.modules[0];
    module.module.id = ModuleId::new(MODULE_ID).unwrap();
    module.module.version = VERSION.into();
    bundle.run.modules = vec![module.module.clone()];
    module.duration_ms = 99_000.0;
    module.context = output.context.into();
    module.context.insert(
        "sandbox".into(),
        json!({
            "engine": "docker", "version": "29.1.3",
            "limits": {"memory_controller": "v2", "memory_bytes": 1073741824,
                       "swap_bytes": 0, "pids": 512}
        }),
    );
    let counters = json!({
        "memory_current_bytes": 12, "memory_peak_bytes": 16, "memory_max_events": 0,
        "oom_kills": 0, "pids_max_events": 0, "cpu_usage_us": 5,
        "cpu_throttled_us": null, "cpu_throttled_periods": null
    });
    module.context.insert(
        "service_cgroups".into(),
        json!({
            "postgres": { "interval_us": 95000000, "before": counters, "after": counters }
        }),
    );
    module.metrics = output.metrics;
    module.warnings = output.warnings;
    module.status = if module.warnings.iter().any(|w| w.code.degrades_result()) {
        ModuleStatus::Degraded
    } else {
        ModuleStatus::Completed
    };
    serde_json::from_slice(&serde_json::to_vec(&bundle).unwrap()).unwrap()
}

fn simulated(n: u64, lag_us: u64, complete: bool) -> Bundle {
    let mut output = new_output();
    for phase in &PHASES {
        let mut summary = BenchResult {
            select_only: Some(phase.select_only),
            scale: Some(10),
            simple_protocol: true,
            clients: Some(8),
            threads: Some(8),
            max_tries: Some(1),
            duration_s: Some(20),
            tps: 1000.0,
            transactions: 20_000,
            failed: Some(0),
            latency_mean_ms: 8.0,
            ..Default::default()
        };
        phase.record_throughput(&mut output, &summary);
        summary.clients = Some(4);
        summary.threads = Some(4);
        summary.scheduled = true;
        summary.schedule_lag_ms = Some(lag_us as f64 / 1000.0);
        summary.max_lag_ms = summary.schedule_lag_ms;
        summary.transactions = n;
        summary.tps = n as f64 / 20.0;
        summary.latency_mean_ms = (n + 19) as f64 / 2.0;
        let deviation = (((n * n - 1) as f64) / 12.0).sqrt();
        summary.latency_stddev_ms = Some((deviation * 1000.0).round() / 1000.0);
        let rows: String = (0..n)
            .map(|i| {
                format!(
                    "{} {} {} 0 1760000000 1234 {lag_us}\n",
                    i % 4,
                    1 + i / 4,
                    (i + 10) * 1000
                )
            })
            .collect();
        phase.record_latency(
            &mut output,
            &summary,
            &latency::Trace::parse(&rows, complete),
        );
    }
    bundle(output)
}

fn accepts(bundle: &Bundle) -> bool {
    validate_bundle(bundle, false)
        .evidence
        .is_ok_and(|e| e.all_contracts_checked())
}

/// Drive the real phase loop without a service. Interruptions after the
/// fourth phase simulate errors during resource collection or cleanup.
fn interrupted(after: usize, incomplete_log: bool) -> Bundle {
    let mut completed = CompletedPhases::default();
    let mut index = 0;
    let result = DatabaseOltp::new().phases(
        &mut completed,
        |key, args| {
            assert_eq!(
                key,
                [
                    "read.tps",
                    "write.tps",
                    "read.latency_mean",
                    "write.latency_mean"
                ][index]
            );
            if index == after {
                return Err(ModuleError::Workload("phase stopped".into()));
            }
            index += 1;
            let scheduled = args.iter().any(|s| s == "--rate");
            let clients = if scheduled { 4 } else { 8 };
            Ok(BenchResult {
                select_only: Some(args.iter().any(|s| s == "-S")),
                scale: Some(10),
                simple_protocol: true,
                clients: Some(clients),
                threads: Some(clients),
                max_tries: Some(1),
                duration_s: Some(20),
                tps: 5.0,
                transactions: 100,
                failed: Some(0),
                latency_mean_ms: 1.0,
                latency_stddev_ms: Some(0.0),
                scheduled,
                schedule_lag_ms: scheduled.then_some(0.2),
                max_lag_ms: scheduled.then_some(0.2),
                ..Default::default()
            })
        },
        |_| {
            let rows: String = (0..100)
                .map(|i| format!("{} {} 1000 0 1760000000 1234 200\n", i % 4, 1 + i / 4))
                .collect();
            Ok(latency::Trace::parse(&rows, !incomplete_log))
        },
    );
    let cause = result.err().unwrap_or(ModuleError::Cancelled);
    let (cause, context) = completed.attach(cause).into_parts();
    let mut b = bundle(new_output());
    let module = &mut b.modules[0];
    module.context = context.into();
    if matches!(cause, ModuleError::Cancelled) {
        module.status = ModuleStatus::Cancelled;
        b.run.state = darcbench_protocol::RunState::Cancelled;
    } else {
        module.status = ModuleStatus::Failed;
        module.error = Some(cause.to_string());
        b.run.state = darcbench_protocol::RunState::Failed;
    }
    serde_json::from_slice(&serde_json::to_vec(&b).unwrap()).unwrap()
}

#[test]
fn pgbench_partial_preserves_only_confirmed_summaries_without_metrics() {
    for after in 0..=4 {
        let b = interrupted(after, false);
        let module = &b.modules[0];
        let counts = darcbench_report::verify_offline(&b).evidence.unwrap();
        assert_eq!(counts.incomplete_modules, 1);
        assert_eq!(counts.contract_checked_modules, 0);
        assert!(module.metrics.is_empty());
        if after == 0 {
            assert!(module.context.is_empty());
            continue;
        }
        let partial = module.context["pgbench_partial"].as_object().unwrap();
        assert_eq!(partial.len(), after);
        for key in &[
            "read.tps",
            "write.tps",
            "read.latency_mean",
            "write.latency_mean",
        ][..after]
        {
            assert_eq!(partial[*key]["transactions"], 100);
            assert!(partial[*key].get("trace").is_none());
        }
    }
    let b = interrupted(3, true);
    let partial = b.modules[0].context["pgbench_partial"].as_object().unwrap();
    assert_eq!(partial.len(), 2);
    assert!(!partial.contains_key("read.latency_mean"));
}

#[test]
fn full_volume_stops_the_second_phase_without_exposing_server_output() {
    let mut completed = CompletedPhases::default();
    let mut executed = Vec::new();
    let outcome = DatabaseOltp::new().phases(
        &mut completed,
        |key, _| {
            executed.push(key);
            if key == "read.tps" {
                return Ok(BenchResult {
                    select_only: Some(true),
                    scale: Some(10),
                    simple_protocol: true,
                    clients: Some(8),
                    threads: Some(8),
                    max_tries: Some(1),
                    duration_s: Some(20),
                    tps: 100.0,
                    transactions: 2000,
                    failed: Some(0),
                    latency_mean_ms: 80.0,
                    ..Default::default()
                });
            }
            let output = Output {
                stdout: "number of failed transactions: 0 (NaN%)\n".into(),
                stderr: "pgbench: error: client 1 script 0 aborted in command 9 query 0: ERROR:  \
                         could not extend file \"private-path\": No space left on device\n"
                    .into(),
                status: Some(2),
                elapsed: Duration::from_millis(10),
            };
            check_pgbench(Some(key), &output)?;
            panic!("an aborted phase cannot supply a summary")
        },
        |_| panic!("a later phase must never run"),
    );
    assert_eq!(executed, ["read.tps", "write.tps"]);
    let (cause, context) = completed.attach(outcome.err().unwrap()).into_parts();
    assert!(matches!(cause, ModuleError::Workload(_)));
    assert_eq!(cause.to_string(), "workload failed: pgbench stopped during write.tps (exit 2). pgbench reported no space left on device.");
    assert_eq!(context["pgbench_partial"].as_object().unwrap().len(), 1);
    assert_eq!(context["pgbench_partial"]["read.tps"]["transactions"], 2000);
    assert!(!serde_json::to_string(&context).unwrap().contains("private"));
    let mut b = bundle(new_output());
    b.run.state = darcbench_protocol::RunState::Failed;
    let m = &mut b.modules[0];
    m.status = ModuleStatus::Failed;
    m.context = context.into();
    m.error = Some(cause.to_string());
    let interrupted = darcbench_report::interrupted_attempts(&b);
    assert_eq!(interrupted.len(), 1);
    let lines = interrupted[0].lines();
    assert!(lines[0].contains("write.tps (exit 2)"));
    assert!(lines[0].contains("No space left"));
    assert!(lines[1].contains("read.tps"));
    assert!(lines[1].contains("2000 transactions"));
}

#[test]
fn pgbench_setup_and_runtime_errors_use_fixed_labels() {
    let mut output = Output {
        stdout: "private-stdout: No space left on device".into(),
        stderr: "private-stderr: No space left on device".into(),
        status: None,
        elapsed: Duration::ZERO,
    };
    let error = check_pgbench(None, &output).unwrap_err();
    assert!(matches!(error, ModuleError::Precondition(_)));
    assert_eq!(
        error.to_string(),
        "precondition not met: pgbench stopped during dataset setup (no exit code)."
    );
    output.status = Some(0);
    assert!(check_pgbench(Some("read.tps"), &output).is_ok());
    output.stderr = "pgbench: error: private: No space left on device\r\n".into();
    for key in [None, Some("read.latency_mean"), Some("write.latency_mean")] {
        let failure = check_pgbench(key, &output).unwrap_err().to_string();
        assert!(!failure.contains("private"));
        assert!(failure.contains(key.unwrap_or("dataset setup")));
        assert!(failure.contains("no space left"));
    }
}

#[test]
fn pgbench_partial_cannot_be_relabelled_or_mixed_with_scored_evidence() {
    fn rejects(b: &Bundle) {
        assert_eq!(
            darcbench_report::verify_offline(b)
                .evidence
                .unwrap_err()
                .field,
            "context.pgbench_partial"
        );
    }
    let failed = interrupted(3, false);
    for (key, field, value) in [
        ("read.tps", "select_only", json!(false)),
        ("write.tps", "failed", json!(1)),
        ("read.latency_mean", "transactions", json!(8193)),
        ("read.latency_mean", "schedule_lag_ms", json!(4.0)),
        ("read.latency_mean", "trace", json!([])),
    ] {
        let mut changed = failed.clone();
        changed.modules[0].context["pgbench_partial"][key][field] = value;
        rejects(&changed);
    }
    let mut success = simulated(100, 2, true);
    let mut mixed = failed.clone();
    mixed.modules[0].metrics = success.modules[0].metrics.clone();
    rejects(&mixed);
    success.modules[0]
        .context
        .extend(failed.modules[0].context.clone());
    rejects(&success);
}

#[test]
fn scheduled_latency_survives_rounding_and_retains_saturated_phases() {
    for (n, metrics) in [(19, 8), (20, 10), (99, 10), (100, 12), (101, 12)] {
        let b = simulated(n, 5000, true);
        let m = &b.modules[0];
        assert_eq!(m.metrics.len(), metrics);
        assert_eq!(m.status == ModuleStatus::Completed, n >= 100);
        assert!(accepts(&b), "{n}");
    }
    let mut b = simulated(100, 5001, true);
    let m = &mut b.modules[0];
    assert_eq!(m.status, ModuleStatus::Degraded);
    assert_eq!(m.metric("read.latency_p50").unwrap().value, 59.0);
    assert_eq!(m.metric("read.latency_p95").unwrap().value, 104.0);
    assert_eq!(m.metric("write.latency_p99").unwrap().value, 108.0);
    assert!(accepts(&b));
    b.modules[0].warnings.pop();
    assert!(!accepts(&b));
}

#[test]
fn a_missing_log_withholds_the_whole_phase_and_preserves_its_rows() {
    let mut b = simulated(100, 20, false);
    assert!(accepts(&b));
    let m = &mut b.modules[0];
    assert_eq!(m.metrics.len(), 2);
    let trace = &mut m.context["write.latency_mean.phase"]["trace"];
    assert_eq!(trace["rows"].as_array().unwrap().len(), 100);
    trace["complete"] = json!(true);
    assert!(!accepts(&b));
}

#[test]
fn credible_summaries_do_not_excuse_missing_or_changed_observations() {
    let b = simulated(100, 2, true);
    assert!(accepts(&b));
    for i in 0..b.modules[0].metrics.len() {
        let mut changed = b.clone();
        let metric = &mut changed.modules[0].metrics[i];
        metric.value *= 1.01;
        metric.summary = single(metric.value);
        assert!(!accepts(&changed), "{i}");
        let mut missing = b.clone();
        let m = &mut missing.modules[0];
        m.status = ModuleStatus::Degraded;
        m.warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            message: "invented excuse".into(),
            metric_key: Some(m.metrics.remove(i).key),
        });
        assert!(!accepts(&missing), "missing {i}");
    }
    for (path, value) in [
        ("/write.tps.phase/clients", json!(4)),
        ("/write.tps.phase/select_only", json!(true)),
        ("/read.latency_mean.phase/offered_tps", json!(400)),
        ("/read.latency_mean.phase/summary/transactions", json!(99)),
        ("/read.latency_mean.phase/summary/duration_s", json!(10)),
        ("/read.latency_mean.phase/summary/failed", json!(1)),
        ("/read.latency_mean.phase/summary/aborted_clients", json!(1)),
        (
            "/read.latency_mean.phase/summary/latency_stddev_ms",
            json!(29.4),
        ),
        ("/read.latency_mean.phase/trace/complete", json!(false)),
        ("/read.latency_mean.phase/trace/rows/0/0", json!(4)),
        ("/read.latency_mean.phase/trace/rows/0/1", json!(2)),
        ("/read.latency_mean.phase/trace/rows/0/2", json!(11000)),
        ("/read.latency_mean.phase/trace/rows/0/3", json!(3)),
        ("/latency_sampling", json!("service_time")),
        ("/sandbox/limits/pids", json!(513)),
        ("/sandbox/limits/memory_bytes", json!(2048)),
        ("/sandbox/limits/swap_bytes", json!(1)),
        ("/sandbox/engine", json!("remote")),
        ("/service_cgroups/postgres/interval_us", json!(120000000)),
        ("/service_cgroups/postgres/after", json!(null)),
        ("/service_cgroups/postgres/after/cpu_usage_us", json!(1)),
        ("/service_cgroups/postgres/after/oom_kills", json!(1)),
        ("/service_cgroups/postgres/after/pids_max_events", json!(1)),
        ("/service_cgroups/postgres/after/cpu_throttled_us", json!(0)),
    ] {
        let mut changed = b.clone();
        let mut context = json!(changed.modules[0].context);
        *context.pointer_mut(path).unwrap() = value;
        changed.modules[0].context = serde_json::from_value(context).unwrap();
        assert!(!accepts(&changed), "{path}");
    }
}

#[test]
fn a_missing_final_snapshot_requires_a_service_warning_and_degraded_status() {
    let mut b = simulated(100, 2, true);
    b.modules[0].context["service_cgroups"]["postgres"]["after"] = json!(null);
    assert!(!accepts(&b));
    b.modules[0].warnings.push(Warning {
        code: WarningCode::ValidationFailed,
        message: "postgres cgroup observation failed. Service stopped.".into(),
        metric_key: None,
    });
    b.modules[0].status = ModuleStatus::Degraded;
    assert!(accepts(&b));
    b.modules[0].warnings.last_mut().unwrap().message = "unrelated failure".into();
    assert!(!accepts(&b));
}

#[test]
fn the_historical_pgbench_contract_does_not_invent_missing_sandbox_evidence() {
    let mut b = simulated(100, 2, true);
    let m = &mut b.modules[0];
    m.context.remove("service_cgroups");
    m.context.remove("sandbox");
    assert!(!accepts(&b));
    let m = &mut b.modules[0];
    m.module.version = "2.0.0".into();
    b.run.modules[0] = m.module.clone();
    assert!(!accepts(&b));
    b.modules[0]
        .context
        .insert("workload_version".into(), json!("2.0.0"));
    assert!(accepts(&b));
}
