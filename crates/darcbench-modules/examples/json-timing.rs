//! Standalone Linux lab diagnostic. No agent output, scores or network.
//! See docs/experiments/2026-12-28-json-timing.md before collecting.
use darcbench_core::module::NullReporter;
use darcbench_core::workloads::{JsonRoundtrip, Workload};
use darcbench_inventory::platform::{available_memory_now, Scope};
use darcbench_inventory::software::ProductionLikelihood;
use darcbench_inventory::storage::MdMonitor;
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
const MIN_HEADROOM: u64 = 512 << 20;
const RSS_LIMIT_KIB: u64 = 256 << 10;
const GROWTH_LIMIT_KIB: u64 = 128 << 10;

fn clock(id: ClockId) -> Option<Duration> {
    let stamp = clock_gettime_dynamic(DynamicClockId::Known(id)).ok()?;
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

fn stat_field(stat: &str, number: usize) -> Option<u64> {
    // Field 2 (comm) can contain spaces and ')'. The suffix starts at field 3.
    stat.rsplit_once(')')?
        .1
        .split_ascii_whitespace()
        .nth(number.checked_sub(3)?)?
        .parse()
        .ok()
}

fn frequency() -> Option<u64> {
    let stat = fs::read_to_string("/proc/thread-self/stat").ok()?;
    let cpu = stat_field(&stat, 39)?;
    fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"
    ))
    .ok()?
    .trim()
    .parse()
    .ok()
    .filter(|v| *v > 0)
}

fn rss_kib(status: &str) -> Option<u64> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let mut fields = value.split_ascii_whitespace();
    let kib = fields.next()?.parse().ok()?;
    (fields.next()? == "kB" && fields.next().is_none() && kib > 0).then_some(kib)
}

#[derive(Clone, Copy)]
struct Memory {
    rss_kib: Option<u64>,
    minor_faults: Option<u64>,
}

fn memory() -> Memory {
    Memory {
        rss_kib: fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| rss_kib(&s)),
        // Field 10 counts this thread's faults. Field 11 includes child activity.
        minor_faults: fs::read_to_string("/proc/thread-self/stat")
            .ok()
            .and_then(|s| stat_field(&s, 10)),
    }
}

fn safe_rss(rss: Option<u64>, initial: Option<u64>) -> bool {
    rss.zip(initial).is_some_and(|(current, start)| {
        current > 0 && current < RSS_LIMIT_KIB && current.saturating_sub(start) < GROWTH_LIMIT_KIB
    })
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
    outer_ns: Option<u128>,
    raw_ns: Option<u128>,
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
    // The inner and outer monotonic intervals surround the raw interval
    // from opposite sides. Snapshot I/O stays outside all three.
    let outer_start = instrument.then(Instant::now);
    let raw_start = instrument.then(|| clock(ClockId::MonotonicRaw)).flatten();
    let start = Instant::now();
    let cpu_start = instrument.then(|| clock(ClockId::ThreadCPUTime)).flatten();
    work()?;
    let cpu_end = instrument.then(|| clock(ClockId::ThreadCPUTime)).flatten();
    let wall_ns = start.elapsed().as_nanos();
    let raw_end = instrument.then(|| clock(ClockId::MonotonicRaw)).flatten();
    let outer_ns = outer_start.map(|t| t.elapsed().as_nanos());
    let after = if instrument {
        snapshot()
    } else {
        Snapshot::default()
    };
    let window_ns = window.elapsed().as_nanos();
    let raw_ns = raw_start
        .zip(raw_end)
        .and_then(|(a, b)| b.checked_sub(a))
        .filter(|d| !d.is_zero())
        .map(|d| d.as_nanos());
    let thread_cpu_ns = cpu_start
        .zip(cpu_end)
        .and_then(|(a, b)| b.checked_sub(a))
        .map(|d| d.as_nanos());
    Ok(Timing {
        wall_ns,
        window_ns,
        outer_ns,
        raw_ns,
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

fn ready() -> io::Result<Option<MdMonitor>> {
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
    let monitor = MdMonitor::for_storage(&inv.storage);
    if inv.storage.md_raid.is_some() && monitor.is_none() {
        return Err(io::Error::other(
            "Linux MD activity or redundancy prevents an isolated measurement",
        ));
    }
    Ok(monitor)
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
    rss_start_kib: Option<u64>,
    rss_end_kib: Option<u64>,
    minor_faults: Option<u64>,
    timing: Timing,
}

fn collect() -> io::Result<()> {
    let md = ready()?;
    let sampler = TelemetrySampler::new();
    let baseline = sampler.cpu_thermals();
    if !safe(baseline, true) || clock(ClockId::ThreadCPUTime).is_none() {
        return Err(io::Error::other(
            "missing thread clock or missing/unsafe CPU thermals",
        ));
    }
    let work = JsonRoundtrip::new();
    let reporter = NullReporter::default();
    trials(
        io::stdout().lock(),
        baseline,
        || {
            (
                sampler.cpu_thermals(),
                available_memory_now(),
                md.as_ref().is_none_or(MdMonitor::remains_idle),
            )
        },
        memory,
        || {
            work.execute_checked(OPERATIONS, &reporter)
                .map_err(io::Error::other)
        },
    )
}

fn trials(
    mut output: impl Write,
    baseline: CpuThermals,
    mut read: impl FnMut() -> (CpuThermals, u64, bool),
    mut read_memory: impl FnMut() -> Memory,
    mut execute: impl FnMut() -> io::Result<u64>,
) -> io::Result<()> {
    let mut expected = None;
    let mut initial_rss = None;
    let started = Instant::now();
    for (batch, &arm) in ORDER.iter().enumerate() {
        for index in 0..WARMUPS + MEASURED {
            let (reading, headroom, idle) = read();
            if !idle {
                return Err(io::Error::other("Linux MD state changed before sample"));
            }
            if !safe(reading, false)
                || reading.cpu_core_coverage != baseline.cpu_core_coverage
                || started.elapsed() >= Duration::from_secs(90)
            {
                return Err(io::Error::other(
                    "temperature, coverage or time limit before sample",
                ));
            }
            // Both arms, including warm-ups. Never reset the baseline between batches.
            let before = read_memory();
            initial_rss = initial_rss.or(before.rss_kib);
            if headroom < MIN_HEADROOM || !safe_rss(before.rss_kib, initial_rss) {
                return Err(io::Error::other(
                    "missing or unsafe RSS or memory headroom before sample",
                ));
            }
            let mut checksum = 0;
            let timing = observe(arm == b'B', || {
                checksum = execute()?;
                Ok(())
            })?;
            let end = read_memory();
            let (after, headroom, idle) = read();
            let row = Row {
                schema: "darcbench.json-timing/3",
                version: darcbench_core::cpu_mixed::VERSION,
                batch,
                arm: char::from(arm),
                index,
                warmup: index < WARMUPS,
                operations: OPERATIONS,
                peak_c: after.cpu_temp_c,
                margin_c: after.cpu_critical_margin_c,
                rss_start_kib: before.rss_kib,
                rss_end_kib: end.rss_kib,
                minor_faults: delta(before.minor_faults, end.minor_faults),
                timing,
            };
            serde_json::to_writer(&mut output, &row)?;
            writeln!(output)?;
            output.flush()?;
            if !idle {
                return Err(io::Error::other("Linux MD state changed after sample"));
            }
            if headroom < MIN_HEADROOM || !safe_rss(end.rss_kib, initial_rss) {
                return Err(io::Error::other(
                    "missing or unsafe RSS or memory headroom after sample",
                ));
            }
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

    const STABLE: Memory = Memory {
        rss_kib: Some(4096),
        minor_faults: Some(42),
    };

    fn cool() -> CpuThermals {
        CpuThermals {
            cpu_temp_c: Some(40.0),
            cpu_critical_margin_c: Some(55.0),
            ..Default::default()
        }
    }

    #[test]
    fn complete_only_after_all_batches_and_post_checks() {
        let mut out = Vec::new();
        let mut faults = 0;
        trials(
            &mut out,
            cool(),
            || (cool(), MIN_HEADROOM, true),
            || {
                faults += 11 * OPERATIONS;
                Memory {
                    minor_faults: Some(faults),
                    ..STABLE
                }
            },
            || Ok(1),
        )
        .expect("write the complete fixture");
        let rows: Vec<serde_json::Value> = out
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(serde_json::from_slice)
            .collect::<Result<_, _>>()
            .expect("decode every diagnostic row");
        assert_eq!(rows.len(), 73);
        assert_eq!(rows[72], serde_json::json!({"complete":true}));
        for (i, row) in rows[..72].iter().enumerate() {
            assert_eq!(row["schema"], "darcbench.json-timing/3");
            let clock = &row["timing"];
            if ORDER[i / 9] == b'B' {
                let outer = clock["outer_ns"].as_u64().expect("outer bracket");
                assert!(clock["wall_ns"].as_u64().expect("inner") <= outer);
                assert!(outer <= clock["window_ns"].as_u64().expect("window"));
            } else {
                assert!(clock["outer_ns"].is_null() && clock["raw_ns"].is_null());
            }
            assert_eq!(row["version"], "4.0.0");
            assert_eq!(row["minor_faults"], 11 * OPERATIONS);
            assert_eq!(row["rss_start_kib"], 4096);
            assert_eq!(row["rss_end_kib"], 4096);
            assert_eq!(row["index"], i % 9);
            assert_eq!(row["batch"], i / 9);
            assert_eq!(row["arm"], char::from(ORDER[i / 9]).to_string());
            assert_eq!(row["warmup"], i % 9 < 2);
        }
        out.clear();
        let mut calls = 0_u64;
        let failed = trials(
            &mut out,
            cool(),
            || {
                calls += 1;
                if calls == 144 {
                    (CpuThermals::default(), MIN_HEADROOM, true)
                } else {
                    (cool(), MIN_HEADROOM, true)
                }
            },
            || STABLE,
            || Ok(1),
        );
        assert!(failed.is_err());
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 72);
        assert!(!out.ends_with(b"{\"complete\":true}\n"));
    }

    #[test]
    fn array_changes_before_or_after_work_withhold_the_completion_marker() {
        for failed_read in [1, 2, 143, 144] {
            let mut calls = 0;
            let mut out = Vec::new();
            let result = trials(
                &mut out,
                cool(),
                || {
                    calls += 1;
                    (cool(), MIN_HEADROOM, calls != failed_read)
                },
                || STABLE,
                || Ok(1),
            );
            assert!(result.is_err());
            assert_eq!(calls, failed_read);
            assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), failed_read / 2);
            assert!(!out.ends_with(b"{\"complete\":true}\n"));
        }
    }

    #[test]
    fn memory_limits_stop_before_work_and_keep_the_aborting_warmup() {
        for (rss_kib, headroom) in [
            (None, MIN_HEADROOM),
            (Some(RSS_LIMIT_KIB), MIN_HEADROOM),
            (Some(1), MIN_HEADROOM - 1),
        ] {
            let mut out = Vec::new();
            let result = trials(
                &mut out,
                cool(),
                || (cool(), headroom, true),
                || Memory { rss_kib, ..STABLE },
                || panic!("unsafe start"),
            );
            assert!(result.is_err() && out.is_empty());
        }
        let mut out = Vec::new();
        let mut calls = 0_u64;
        let result = trials(
            &mut out,
            cool(),
            || (cool(), MIN_HEADROOM, true),
            || {
                // A cumulative rise in two steps, each below the growth limit.
                let rss = 4096 + calls.div_ceil(2) * (GROWTH_LIMIT_KIB / 2);
                calls += 1;
                Memory {
                    rss_kib: Some(rss),
                    minor_faults: None,
                }
            },
            || Ok(1),
        );
        assert!(result.is_err());
        assert_eq!(calls, 4);
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 2);
        assert!(!out.ends_with(b"{\"complete\":true}\n"));
        assert!(safe_rss(Some(4096), Some(8192)));
    }

    #[test]
    fn linux_fields_distinguish_faults_from_children_and_check_rss_units() {
        let stat = "1 (a ) thread) R 1 2 3 4 5 6 0 999 1000";
        assert_eq!(stat_field(stat, 10), Some(0));
        assert_eq!(stat_field("1 (thread) R 1 2", 10), None);
        assert_eq!(rss_kib("VmSize:\t123 kB\nVmRSS:\t  456 kB\n"), Some(456));
        for text in ["", "VmRSS: 0 kB", "VmRSS: 1 MB", "VmRSS: 10 kB x"] {
            assert_eq!(rss_kib(text), None);
        }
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
        assert!(timing.raw_ns.is_none() && timing.outer_ns.is_none());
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
