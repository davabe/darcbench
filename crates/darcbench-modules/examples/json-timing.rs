//! Standalone Linux lab diagnostic. No agent output, scores or network.
//! See docs/experiments/2026-12-28-json-timing.md before collecting.
use darcbench_core::module::NullReporter;
use darcbench_core::workloads::{JsonRoundtrip, Workload};
use darcbench_inventory::platform::Scope;
use darcbench_inventory::software::ProductionLikelihood;
use darcbench_inventory::telemetry::CpuThermals;
use darcbench_inventory::{Inventory, TelemetrySampler};
use rustix::time::{clock_gettime_dynamic, ClockId, DynamicClockId};
use serde::Serialize;
use std::fs;
use std::io::{self, Write};
use std::time::{Duration, Instant};

const ORDER: &[u8] = b"ABBABAAB";
const OPERATIONS: u64 = 2048;
const WARMUPS: usize = 2;
const MEASURED: usize = 7;

fn thread_time() -> Option<Duration> {
    let stamp = clock_gettime_dynamic(DynamicClockId::Known(ClockId::ThreadCPUTime)).ok()?;
    Duration::try_from(stamp).ok()
}

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key).then(|| value.trim().parse().ok())?
    })
}

#[derive(Default)]
struct Snapshot {
    voluntary: Option<u64>,
    involuntary: Option<u64>,
    migrations: Option<u64>,
    frequency_khz: Option<u64>,
}

fn frequency() -> Option<u64> {
    // Field 39 is the last CPU. The parenthesised command can include spaces and ')'.
    let stat = fs::read_to_string("/proc/thread-self/stat").ok()?;
    let cpu: u32 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(36)?
        .parse()
        .ok()?;
    fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"
    ))
    .ok()?
    .trim()
    .parse()
    .ok()
    .filter(|v| *v > 0)
}

fn snapshot() -> Snapshot {
    let text = fs::read_to_string("/proc/thread-self/sched").unwrap_or_default();
    Snapshot {
        voluntary: field(&text, "nr_voluntary_switches"),
        involuntary: field(&text, "nr_involuntary_switches"),
        migrations: field(&text, "se.nr_migrations"),
        frequency_khz: frequency(),
    }
}

fn delta(start: Option<u64>, end: Option<u64>) -> Option<u64> {
    end?.checked_sub(start?)
}

#[derive(Serialize)]
struct Timing {
    wall_ns: u128,
    window_ns: u128,
    thread_cpu_ns: Option<u128>,
    voluntary: Option<u64>,
    involuntary: Option<u64>,
    migrations: Option<u64>,
    start_khz: Option<u64>,
    end_khz: Option<u64>,
}

fn observe(instrument: bool, work: impl FnOnce() -> io::Result<()>) -> io::Result<Timing> {
    let window = Instant::now();
    let before = if instrument {
        snapshot()
    } else {
        Snapshot::default()
    };
    let start = Instant::now();
    let cpu_start = instrument.then(thread_time).flatten();
    work()?;
    let cpu_end = instrument.then(thread_time).flatten();
    let wall_ns = start.elapsed().as_nanos();
    let after = if instrument {
        snapshot()
    } else {
        Snapshot::default()
    };
    let window_ns = window.elapsed().as_nanos();
    let thread_cpu_ns = cpu_start
        .zip(cpu_end)
        .and_then(|(a, b)| b.checked_sub(a))
        .map(|d| d.as_nanos());
    Ok(Timing {
        wall_ns,
        window_ns,
        thread_cpu_ns,
        voluntary: delta(before.voluntary, after.voluntary),
        involuntary: delta(before.involuntary, after.involuntary),
        migrations: delta(before.migrations, after.migrations),
        start_khz: before.frequency_khz,
        end_khz: after.frequency_khz,
    })
}

fn safe(t: CpuThermals, starting: bool) -> bool {
    let (limit, reserve) = if starting { (80.0, 10.0) } else { (85.0, 5.0) };
    t.cpu_temp_c.is_some_and(|v| v > 0.0 && v < limit)
        && t.cpu_critical_margin_c
            .is_some_and(|v| v.is_finite() && v > reserve)
        && t.cpu_core_coverage.is_none_or(|c| {
            !c.must_stop(
                t.cpu_temp_c,
                t.cpu_critical_margin_c,
                t.cpu_critical_margin_partial,
                starting,
            )
        })
}

fn ready() -> io::Result<()> {
    let inv = Inventory::collect();
    if inv.platform.running_as_root
        || inv.platform.scope != Scope::BareMetal
        || inv.software.production_likelihood != ProductionLikelihood::Unlikely
        || !inv.platform.load1.is_some_and(|v| (0.0..0.7).contains(&v))
    {
        return Err(io::Error::other(
            "requires a non-root user on an idle, dedicated physical lab host",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
struct Row {
    schema: &'static str,
    version: &'static str,
    batch: usize,
    arm: char,
    index: usize,
    warmup: bool,
    operations: u64,
    peak_c: Option<f64>,
    margin_c: Option<f64>,
    timing: Timing,
}

fn collect() -> io::Result<()> {
    ready()?;
    let sampler = TelemetrySampler::new();
    let baseline = sampler.cpu_thermals();
    if !safe(baseline, true) || thread_time().is_none() {
        return Err(io::Error::other(
            "missing thread clock or missing/unsafe CPU thermals",
        ));
    }
    let work = JsonRoundtrip::new();
    let reporter = NullReporter::default();
    trials(
        io::stdout().lock(),
        baseline,
        || sampler.cpu_thermals(),
        || {
            work.execute_checked(OPERATIONS, &reporter)
                .map_err(io::Error::other)
        },
    )
}

fn trials(
    mut output: impl Write,
    baseline: CpuThermals,
    mut read: impl FnMut() -> CpuThermals,
    mut execute: impl FnMut() -> io::Result<u64>,
) -> io::Result<()> {
    let mut expected = None;
    let started = Instant::now();
    for (batch, &arm) in ORDER.iter().enumerate() {
        for index in 0..WARMUPS + MEASURED {
            let reading = read();
            if !safe(reading, false)
                || reading.cpu_core_coverage != baseline.cpu_core_coverage
                || started.elapsed() >= Duration::from_secs(90)
            {
                return Err(io::Error::other(
                    "temperature, coverage or time limit before sample",
                ));
            }
            let mut checksum = 0;
            let timing = observe(arm == b'B', || {
                checksum = execute()?;
                Ok(())
            })?;
            let after = read();
            let row = Row {
                schema: "darcbench.json-timing/1",
                version: darcbench_core::cpu_mixed::VERSION,
                batch,
                arm: char::from(arm),
                index,
                warmup: index < WARMUPS,
                operations: OPERATIONS,
                peak_c: after.cpu_temp_c,
                margin_c: after.cpu_critical_margin_c,
                timing,
            };
            serde_json::to_writer(&mut output, &row)?;
            writeln!(output)?;
            output.flush()?;
            if checksum == 0
                || checksum != *expected.get_or_insert(checksum)
                || !safe(after, false)
                || after.cpu_core_coverage != baseline.cpu_core_coverage
                || started.elapsed() >= Duration::from_secs(90)
            {
                return Err(io::Error::other(
                    "checksum, temperature, coverage or time limit after sample",
                ));
            }
        }
    }
    writeln!(output, "{{\"complete\":true}}")?;
    output.flush()
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("--check"), None) => {
            let timing = observe(true, || {
                std::thread::sleep(Duration::from_millis(30));
                Ok(())
            })?;
            println!("{}", serde_json::to_string(&timing)?);
            Ok(())
        }
        (Some("--collect"), None) if !cfg!(debug_assertions) => collect(),
        _ => Err(io::Error::other(
            "use --check, or --collect on an idle dedicated physical machine with a release build",
        )),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn complete_only_after_all_batches_and_post_checks() {
        let cool = CpuThermals {
            cpu_temp_c: Some(40.0),
            cpu_critical_margin_c: Some(55.0),
            ..Default::default()
        };
        let mut out = Vec::new();
        trials(&mut out, cool, || cool, || Ok(1)).expect("write the complete fixture");
        let rows: Vec<serde_json::Value> = out
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(serde_json::from_slice)
            .collect::<Result<_, _>>()
            .expect("decode every diagnostic row");
        assert_eq!(rows.len(), 73);
        assert_eq!(rows[72], serde_json::json!({"complete":true}));
        for (i, row) in rows[..72].iter().enumerate() {
            assert_eq!(row["index"], i % 9);
            assert_eq!(row["batch"], i / 9);
            assert_eq!(row["arm"], char::from(ORDER[i / 9]).to_string());
            assert_eq!(row["warmup"], i % 9 < 2);
        }
        out.clear();
        let mut calls = 0;
        let failed = trials(
            &mut out,
            cool,
            || {
                calls += 1;
                if calls == 144 {
                    CpuThermals::default()
                } else {
                    cool
                }
            },
            || Ok(1),
        );
        assert!(failed.is_err());
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 72);
        assert!(!out.ends_with(b"{\"complete\":true}\n"));
    }

    #[test]
    fn counters_preserve_missing_and_reset() {
        let info = "nr_involuntary_switches : 23\nnr_voluntary_switches : 9\n";
        assert_eq!(field(info, "nr_voluntary_switches"), Some(9));
        assert_eq!(field(info, "se.nr_migrations"), None);
        assert_eq!(delta(Some(7), Some(7)), Some(0));
        assert_eq!(delta(Some(7), Some(6)), None);
        assert_eq!(delta(None, Some(6)), None);
    }

    #[test]
    fn control_does_not_claim_cpu_time() {
        let timing = observe(false, || Ok(())).expect("time the uninstrumented control");
        assert!(timing.window_ns >= timing.wall_ns);
        assert!(timing.thread_cpu_ns.is_none());
        assert!(timing.migrations.is_none());
        assert!(observe(true, || Err(io::Error::other("failed"))).is_err());
    }

    #[test]
    fn preserve_the_stricter_start_limits() {
        let mut t = CpuThermals {
            cpu_temp_c: Some(79.0),
            cpu_critical_margin_c: Some(11.0),
            ..Default::default()
        };
        assert!(safe(t, true));
        t.cpu_temp_c = Some(80.0);
        assert!(!safe(t, true) && safe(t, false));
        t.cpu_temp_c = Some(85.0);
        assert!(!safe(t, false));
        t.cpu_temp_c = Some(64.0);
        for margin in [Some(5.0), None, Some(f64::NAN)] {
            t.cpu_critical_margin_c = margin;
            assert!(!safe(t, false));
        }
    }
}
