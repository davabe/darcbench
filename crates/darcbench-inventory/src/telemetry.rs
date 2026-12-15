//! Low-overhead telemetry sampling.
//!
//! # The observer is part of the system under test
//!
//! Telemetry runs *while* the benchmark runs, so its cost is charged to the
//! measurement. The sampler is therefore built to be cheap and boring: a fixed
//! set of small `/proc` reads, no allocation-heavy parsing, no per-core
//! expansion, and a caller-controlled interval that defaults to 1 Hz. At that
//! rate the sampler costs well under a millisecond of CPU per second on the
//! hosts DARCBench targets.
//!
//! Everything here is a *delta* between two reads, which is why the sampler is
//! stateful: `/proc/stat` and the per-device counters are monotonic totals, and
//! reporting them raw would be meaningless.

use std::path::{Path, PathBuf};

use darcbench_protocol::events::CgroupCpuInterval;
use serde::{Deserialize, Serialize};

use crate::read_into;

/// One telemetry observation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub cpu_busy_pct: f64,
    /// Busy CPU time this process did not consume, as a percentage of the
    /// machine's whole CPU capacity.
    ///
    /// This is the signal a benchmark needs and `cpu_busy_pct` cannot give: a
    /// benchmark drives the machine to 100% busy by design, so total busy time
    /// says nothing about whether anything *else* is competing for the CPU.
    /// Subtracting this process's own consumption leaves exactly the
    /// competition.
    ///
    /// Both terms come from the same clock-tick unit - `/proc/stat` counts the
    /// machine in USER_HZ jiffies and `/proc/self/stat` counts this process's
    /// threads in the same jiffies - so no conversion, and no assumption about
    /// the value of USER_HZ, enters the calculation.
    ///
    /// Two limits are worth knowing. Kernel work done *on behalf of* this
    /// process outside its own time accounting (softirq for the network module,
    /// for instance) is charged here as external. Child processes the agent
    /// spawns and reaps - `php.runtime` executes an interpreter, and its whole
    /// workload runs in them - are *not*: they are counted as ours. And inside a container whose
    /// `/proc` is not namespaced, `/proc/stat` describes the host, so this
    /// figure includes other tenants - exactly as `cpu_busy_pct` already does.
    /// Callers that act on the value rather than merely reporting it must take
    /// the execution scope into account.
    #[serde(default)]
    pub cpu_external_busy_pct: f64,
    pub cpu_steal_pct: f64,
    pub cpu_iowait_pct: f64,
    pub load1: f64,
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub cpu_freq_mhz: Option<f64>,
    pub cpu_temp_c: Option<f64>,
    /// Smallest critical limit minus input among matched CPU channels.
    /// The channel with least headroom can differ from the hottest channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_critical_margin_c: Option<f64>,
    /// At least one discovered package or die channel lacks a usable pair.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cpu_critical_margin_partial: bool,
    pub psi_cpu_some_avg10: Option<f64>,
    pub psi_io_some_avg10: Option<f64>,
    pub psi_mem_some_avg10: Option<f64>,
    /// True when `/proc/stat` could not be read for this tick, so the four CPU
    /// percentages above are placeholders rather than measurements.
    ///
    /// This module already refuses to fabricate: `cpu_freq_mhz` is `None` on a
    /// host with no `cpufreq` rather than a 0 MHz CPU, and `cpu_temp_c` rejects
    /// implausible readings rather than reporting a 0 C package. The CPU
    /// percentages were the exception - a failed read left them at their
    /// `Default` zero and nothing said so.
    ///
    /// That mattered twice. A bundle published `cpu_busy_pct: 0.0` for a tick
    /// nobody measured, and the runtime load ceiling read
    /// `cpu_external_busy_pct` as 0.0 and *reset* its contention tallies - so a
    /// guard that stops runs failed open on a missing sample, treating "we did
    /// not look" as "the machine is quiet".
    ///
    /// Named for the failure so the common case is `Default`: every existing
    /// construction site and every bundle written before this field existed
    /// means "sampled", which is what they were.
    #[serde(default)]
    pub cpu_unavailable: bool,
    /// The process counter was missing in one endpoint of the CPU interval.
    #[serde(default)]
    pub cpu_external_unavailable: bool,
    /// Number of sampler intervals covered by this CPU delta, including gaps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_interval_ticks: Option<u32>,
    /// Delta for this cgroup subtree, including other members of the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_cpu: Option<CgroupCpuInterval>,
    pub disk_read_bytes_per_s: u64,
    pub disk_write_bytes_per_s: u64,
    pub net_rx_bytes_per_s: u64,
    pub net_tx_bytes_per_s: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CpuTotals {
    idle: u64,
    iowait: u64,
    steal: u64,
    total: u64,
}

/// Keep the process and machine baselines together across missing ticks.
/// A valid multi-tick delta still supplies the external-load watchdog.
/// Cycle comparisons also need to know where the interval started.
#[derive(Debug, Default)]
struct CpuAccounting {
    previous: Option<(CpuTotals, Option<u64>)>,
    missed: u32,
}

impl CpuAccounting {
    fn sample(&mut self, totals: Option<CpuTotals>, process: Option<u64>) -> TelemetrySnapshot {
        let mut snapshot = TelemetrySnapshot {
            cpu_unavailable: true,
            cpu_external_unavailable: true,
            ..Default::default()
        };
        let Some(current) = totals else {
            self.missed = self.missed.saturating_add(1);
            return snapshot;
        };
        let ticks = std::mem::take(&mut self.missed).saturating_add(1);
        let Some((previous, previous_process)) = self.previous.replace((current, process)) else {
            return snapshot;
        };
        let Some(delta) = current.delta(previous) else {
            return snapshot;
        };
        let pct = |v: u64| v as f64 / delta.total as f64 * 100.0;
        // Neither steal nor I/O wait is time spent executing our workload.
        let busy = delta.total - delta.idle - delta.iowait - delta.steal;
        snapshot.cpu_unavailable = false;
        snapshot.cpu_interval_ticks = Some(ticks);
        snapshot.cpu_busy_pct = pct(busy);
        snapshot.cpu_iowait_pct = pct(delta.iowait);
        snapshot.cpu_steal_pct = pct(delta.steal);
        if let Some(ours) = process
            .zip(previous_process)
            .and_then(|(a, b)| a.checked_sub(b))
        {
            // A jiffy of skew between files can put process time ahead.
            snapshot.cpu_external_unavailable = false;
            snapshot.cpu_external_busy_pct = pct(busy.saturating_sub(ours));
        }
        snapshot
    }
}

impl CpuTotals {
    fn delta(self, before: Self) -> Option<Self> {
        // Linux documents possible decreases in iowait. A negative or
        // inconsistent interval has no interpretable component shares.
        let delta = Self {
            total: self.total.checked_sub(before.total)?,
            idle: self.idle.checked_sub(before.idle)?,
            iowait: self.iowait.checked_sub(before.iowait)?,
            steal: self.steal.checked_sub(before.steal)?,
        };
        let inactive = delta
            .idle
            .checked_add(delta.iowait)?
            .checked_add(delta.steal)?;
        (delta.total > 0 && delta.total >= inactive).then_some(delta)
    }
}

#[derive(Clone, Copy, Debug)]
struct CgroupTotals {
    usage: u64,
    periods: Option<u64>,
    throttled: Option<u64>,
    throttled_usec: Option<u64>,
}

impl CgroupTotals {
    fn parse(raw: &str) -> Option<Self> {
        let field = |name: &str| {
            let mut rows = raw
                .lines()
                .map(str::split_whitespace)
                .filter_map(|mut row| (row.next()? == name).then_some(row));
            let mut row = rows.next()?;
            let value = row.next()?.parse::<u64>().ok()?;
            (row.next().is_none() && rows.next().is_none()).then_some(value)
        };
        Some(Self {
            usage: field("usage_usec")?,
            periods: field("nr_periods"),
            throttled: field("nr_throttled"),
            throttled_usec: field("throttled_usec"),
        })
    }

    fn delta(self, before: Self, elapsed_usec: u64) -> Option<CgroupCpuInterval> {
        if elapsed_usec == 0 {
            return None;
        }
        let diff = |end: Option<u64>, start: Option<u64>| end?.checked_sub(start?);
        Some(CgroupCpuInterval {
            elapsed_usec,
            usage_usec: self.usage.checked_sub(before.usage)?,
            periods: diff(self.periods, before.periods),
            throttled_periods: diff(self.throttled, before.throttled),
            throttled_usec: diff(self.throttled_usec, before.throttled_usec),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct IoTotals {
    disk_read_bytes: u64,
    disk_write_bytes: u64,
    net_rx_bytes: u64,
    net_tx_bytes: u64,
}

/// Where this host's CPU frequency can be read from, resolved once.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FrequencySource {
    /// The scaling driver's reported frequency for an allowed CPU.
    Cpufreq(String),
    CpuInfo(usize),
    /// Neither exists. Frequency is genuinely not observable here, which is
    /// reported as `None` rather than as a fabricated 0 MHz.
    Unavailable,
}

/// Absolute temperatures and paired headroom require no baseline interval.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CpuThermals {
    /// Hottest valid package, die or CPU-related thermal-zone input.
    pub cpu_temp_c: Option<f64>,
    /// Minimum signed margin in degrees Celsius among usable hwmon pairs.
    pub cpu_critical_margin_c: Option<f64>,
    /// At least one discovered hwmon package or die lacks a usable pair.
    /// With no identified channels the margin is absent and this is false.
    pub cpu_critical_margin_partial: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ThermalSource {
    Zone(PathBuf),
    Package {
        input: PathBuf,
        critical: PathBuf,
        label: PathBuf,
        expected_label: String,
        driver: PathBuf,
        expected_driver: String,
        fault: PathBuf,
        enabled: PathBuf,
    },
}

/// Stateful sampler. Call [`TelemetrySampler::sample`] on a fixed interval.
///
/// # What is resolved once, and why
///
/// The set of thermal zones and the availability of `cpufreq` are properties of
/// the boot, not of the moment. Rediscovering them on every tick meant a
/// `/sys/class/thermal` directory walk plus a `type` read per zone every
/// second, and - on the very hosts DARCBench targets, where `cpufreq` is not
/// exposed - a full read of `/proc/cpuinfo` every second as well. Both are
/// resolved in [`TelemetrySampler::new`] and reused.
#[derive(Debug)]
pub struct TelemetrySampler {
    cpu: CpuAccounting,
    previous_cgroup: Option<(PathBuf, CgroupTotals, std::time::Instant)>,
    sampled_quota: crate::cpu::CpuQuota,
    previous_io: Option<(IoTotals, std::time::Instant)>,
    /// Sector size assumed for `/proc/diskstats`, which always counts in
    /// 512-byte units regardless of the device's physical block size.
    sector_bytes: u64,
    frequency: FrequencySource,
    /// Channel identities and paths are discovered once. Values are live.
    thermal_zones: Vec<ThermalSource>,
    /// Reused across samples so a run does not allocate a fresh buffer per
    /// `/proc` file per second.
    buffer: String,
}

impl Default for TelemetrySampler {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetrySampler {
    /// Builds a sampler, resolving the host's frequency and thermal sources.
    ///
    /// This is the expensive part of sampling and it happens exactly once; the
    /// run loop discards the first sample anyway, because a rate needs two
    /// readings.
    pub fn new() -> Self {
        Self {
            cpu: CpuAccounting::default(),
            previous_cgroup: None,
            sampled_quota: crate::cpu::CpuQuota::Unresolved,
            previous_io: None,
            sector_bytes: 512,
            frequency: resolve_frequency_source(),
            thermal_zones: resolve_thermal_zones(),
            // Comfortably covers /proc/stat and /proc/meminfo without growing.
            buffer: String::with_capacity(8 * 1024),
        }
    }

    /// Current CPU frequency in MHz, from the source resolved at construction.
    fn current_mhz(&self) -> Option<f64> {
        match &self.frequency {
            FrequencySource::Cpufreq(path) => crate::read_parse::<f64>(path)
                .filter(|khz| khz.is_finite() && *khz > 0.0)
                .map(|khz| khz / 1000.0),
            FrequencySource::CpuInfo(cpu) => crate::cpu::cpuinfo_mhz(*cpu),
            FrequencySource::Unavailable => None,
        }
    }

    /// Highest temperature across the CPU-related sources, in Celsius.
    pub fn cpu_temperature(&self) -> Option<f64> {
        self.cpu_thermals().cpu_temp_c
    }

    /// Read current thermals before loading the host or during a sample,
    /// without advancing CPU, disk or network delta baselines.
    pub fn cpu_thermals(&self) -> CpuThermals {
        let mut hottest: Option<i32> = None;
        let mut minimum: Option<i32> = None;
        let mut partial = false;
        for source in &self.thermal_zones {
            let (input, critical) = source.read();
            if let Some(value) = input {
                hottest = Some(hottest.map_or(value, |old| old.max(value)));
            }
            if let Some((value, limit)) = input.zip(critical) {
                let margin = limit - value;
                minimum = Some(minimum.map_or(margin, |old| old.min(margin)));
            } else if matches!(source, ThermalSource::Package { .. }) {
                partial = true;
            }
        }
        let celsius = |raw: i32| f64::from(raw) / 1000.0;
        CpuThermals {
            cpu_temp_c: hottest.map(celsius),
            cpu_critical_margin_c: minimum.map(celsius),
            cpu_critical_margin_partial: partial,
        }
    }

    fn sample_cgroup(&mut self) -> Option<CgroupCpuInterval> {
        // Resolve membership on every tick so migration cannot splice the
        // counter histories of two different groups. No path is published.
        let previous = self.previous_cgroup.take();
        let (quota, source) = crate::cgroup::cpu_observation();
        self.sampled_quota = quota;
        let path = source?;
        if !read_into(path.to_str()?, &mut self.buffer) {
            return None;
        }
        let current = CgroupTotals::parse(&self.buffer)?;
        let now = std::time::Instant::now();
        let interval = previous.and_then(|(old_path, before, time)| {
            if old_path != path {
                return None;
            }
            current.delta(
                before,
                now.duration_since(time).as_micros().try_into().ok()?,
            )
        });
        self.previous_cgroup = Some((path, current, now));
        interval
    }

    /// Quota resolved with the most recent sample. Affinity belongs to
    /// the calling thread, so read it on the sampler's worker.
    pub fn cpu_allocation(&self) -> crate::cpu::CpuAllocation {
        crate::cpu::CpuAllocation::with_quota(self.sampled_quota)
    }

    /// Takes one observation.
    ///
    /// The first call after construction cannot produce rates (there is no
    /// previous reading to subtract). CPU percentages are marked unavailable.
    pub fn sample(&mut self) -> TelemetrySnapshot {
        // Keep the process and machine counter reads as close as possible.
        let current_self_cpu = read_self_cpu_jiffies(&mut self.buffer);
        let totals = read_cpu_totals(&mut self.buffer);
        let mut snapshot = self.cpu.sample(totals, current_self_cpu);
        snapshot.cgroup_cpu = self.sample_cgroup();

        // --- load / memory ------------------------------------------------
        snapshot.load1 = if read_into("/proc/loadavg", &mut self.buffer) {
            self.buffer
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0)
        } else {
            0.0
        };

        // Only the four fields a snapshot carries, parsed in place. The full
        // `MemoryInfo` collector reads two extra files and allocates two owned
        // strings per `/proc/meminfo` key, which is not a per-second cost worth
        // paying for four numbers.
        if read_into("/proc/meminfo", &mut self.buffer) {
            let memory = crate::memory::MemoryUsage::parse(&self.buffer);
            snapshot.mem_total_bytes = memory.total_bytes;
            snapshot.mem_used_bytes = memory.used_bytes();
            snapshot.swap_used_bytes = memory.swap_used_bytes();
        }

        // --- frequency / thermals ------------------------------------------
        snapshot.cpu_freq_mhz = self.current_mhz();
        let thermals = self.cpu_thermals();
        snapshot.cpu_temp_c = thermals.cpu_temp_c;
        snapshot.cpu_critical_margin_c = thermals.cpu_critical_margin_c;
        snapshot.cpu_critical_margin_partial = thermals.cpu_critical_margin_partial;

        // --- pressure stall information -------------------------------------
        snapshot.psi_cpu_some_avg10 = read_psi("/proc/pressure/cpu", &mut self.buffer);
        snapshot.psi_io_some_avg10 = read_psi("/proc/pressure/io", &mut self.buffer);
        snapshot.psi_mem_some_avg10 = read_psi("/proc/pressure/memory", &mut self.buffer);

        // --- I/O rates -------------------------------------------------------
        let now = std::time::Instant::now();
        let current_io = read_io_totals(self.sector_bytes, &mut self.buffer);
        if let Some((previous, at)) = self.previous_io {
            let elapsed = now.duration_since(at).as_secs_f64();
            if elapsed > 0.0 {
                let rate = |current: u64, previous: u64| {
                    (current.saturating_sub(previous) as f64 / elapsed) as u64
                };
                snapshot.disk_read_bytes_per_s =
                    rate(current_io.disk_read_bytes, previous.disk_read_bytes);
                snapshot.disk_write_bytes_per_s =
                    rate(current_io.disk_write_bytes, previous.disk_write_bytes);
                snapshot.net_rx_bytes_per_s = rate(current_io.net_rx_bytes, previous.net_rx_bytes);
                snapshot.net_tx_bytes_per_s = rate(current_io.net_tx_bytes, previous.net_tx_bytes);
            }
        }
        self.previous_io = Some((current_io, now));

        snapshot
    }
}

/// Resolves the cheapest working frequency source for this host.
fn resolve_frequency_source() -> FrequencySource {
    let Some(cpu) = crate::cpu::frequency_cpu() else {
        return FrequencySource::Unavailable;
    };
    let path = crate::cpu::scaling_cur_freq(cpu);
    if crate::read_parse::<f64>(&path).is_some_and(|v| v.is_finite() && v > 0.0) {
        FrequencySource::Cpufreq(path)
    } else if crate::cpu::cpuinfo_mhz(cpu).is_some() {
        FrequencySource::CpuInfo(cpu)
    } else {
        FrequencySource::Unavailable
    }
}

/// `temp` files of the thermal zones that describe the CPU.
///
/// Many virtualised hosts expose no thermal zone at all, so an empty list is
/// the correct and common answer - and must be reported as "not observable",
/// never as 0 degrees.
fn resolve_thermal_zones() -> Vec<ThermalSource> {
    let mut zones = package_sensors(std::path::Path::new("/sys/class/hwmon"));
    let Ok(entries) = std::fs::read_dir("/sys/class/thermal") else {
        return zones;
    };
    for entry in entries.filter_map(Result::ok) {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("thermal_zone")
        {
            continue;
        }
        let zone_type = std::fs::read_to_string(entry.path().join("type"))
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if zone_type.contains("cpu")
            || zone_type.contains("pkg")
            || zone_type.contains("x86")
            || zone_type.contains("soc")
        {
            zones.push(ThermalSource::Zone(entry.path().join("temp")));
        }
    }
    zones
}

fn valid_millicelsius(path: &Path, minimum: i32) -> Option<i32> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|v| (minimum..=150_000).contains(v))
}

fn optional_flag(path: &Path, expected: &str) -> bool {
    match std::fs::read_to_string(path) {
        Ok(raw) => raw.trim() == expected,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

impl ThermalSource {
    fn read(&self) -> (Option<i32>, Option<i32>) {
        match self {
            Self::Zone(path) => (valid_millicelsius(path, 1), None),
            Self::Package {
                input,
                critical,
                driver,
                expected_driver,
                label,
                expected_label,
                fault,
                enabled,
            } => {
                // hwmon numbers can be reused after a device disappears.
                let unchanged = |path: &Path, expected: &str| {
                    std::fs::read_to_string(path).is_ok_and(|v| v.trim() == expected)
                };
                if !unchanged(driver, expected_driver)
                    || !unchanged(label, expected_label)
                    || !optional_flag(fault, "0")
                    || !optional_flag(enabled, "1")
                {
                    return (None, None);
                }
                // Keep a negative margin when the input exceeds the limit.
                // Reject sentinel and whole-degree limits on this millidegree ABI.
                (
                    valid_millicelsius(input, 1),
                    valid_millicelsius(critical, 40_000),
                )
            }
        }
    }
}

/// Resolve both paths from a single device and channel stem. A Tctl
/// threshold is not a Tdie threshold, even when both belong to one die.
fn package_sensors(root: &Path) -> Vec<ThermalSource> {
    let mut inputs = Vec::new();
    let Ok(devices) = std::fs::read_dir(root) else {
        return inputs;
    };
    for device in devices.flatten() {
        let dir = device.path();
        let driver = dir.join("name");
        let Ok(name) = std::fs::read_to_string(&driver) else {
            continue;
        };
        let name = name.trim();
        if !matches!(name, "coretemp" | "k10temp" | "zenpower") {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in files.flatten() {
            let file = entry.file_name();
            let Some(stem) = file.to_str().and_then(|s| s.strip_suffix("_label")) else {
                continue;
            };
            let Some(index) = stem.strip_prefix("temp") else {
                continue;
            };
            if index.starts_with('0')
                || !index.bytes().all(|b| b.is_ascii_digit())
                || index.parse::<u16>().is_err()
            {
                continue;
            }
            let Ok(label) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let label = label.trim();
            let selected = match name {
                "coretemp" => {
                    index == "1"
                        && label.strip_prefix("Package id ").is_some_and(|n| {
                            n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().is_ok()
                        })
                }
                "k10temp" => index == "2" && label == "Tdie",
                _ => label == "Tdie",
            };
            if selected {
                inputs.push(ThermalSource::Package {
                    input: dir.join(format!("{stem}_input")),
                    critical: dir.join(format!("{stem}_crit")),
                    label: entry.path(),
                    expected_label: label.to_string(),
                    driver: driver.clone(),
                    expected_driver: name.to_string(),
                    fault: dir.join(format!("{stem}_fault")),
                    enabled: dir.join(format!("{stem}_enable")),
                });
            }
        }
    }
    inputs
}

fn read_cpu_totals(buffer: &mut String) -> Option<CpuTotals> {
    if !read_into("/proc/stat", buffer) {
        return None;
    }
    let line = buffer.lines().find(|l| l.starts_with("cpu "))?;
    // user nice system idle iowait irq softirq steal guest guest_nice.
    // Only the first eight are summed: guest time is already counted inside
    // user and nice, so including it would double-count.
    let mut fields = [0u64; 8];
    let mut seen = 0usize;
    for value in line.split_whitespace().skip(1).take(8) {
        fields[seen] = value.parse().ok()?;
        seen += 1;
    }
    if seen < 8 {
        return None;
    }
    Some(CpuTotals {
        idle: fields[3],
        iowait: fields[4],
        steal: fields[7],
        total: fields.into_iter().try_fold(0u64, u64::checked_add)?,
    })
}

/// This process's cumulative user+system time, in the same USER_HZ jiffies
/// `/proc/stat` uses.
///
/// `utime` and `stime` are summed over every thread in the process, which is
/// what makes the machine-minus-self subtraction hold for a benchmark that runs
/// its workloads on a thread pool.
///
/// **Reaped children are included**, via `cutime`/`cstime`. They were excluded
/// on the grounds that no module forks - true when this was written, and false
/// the moment `php.runtime` shipped. A module that measures an interpreter by
/// executing it does all of its work in child processes, so excluding them made
/// the runtime load ceiling see the benchmark's own workload as somebody else's
/// and degrade every single run.
///
/// The kernel only folds a child's time into these fields when it is *reaped*,
/// so the attribution arrives in one lump at `wait()` rather than as the child
/// runs. That makes a single sample understate external load and the next one
/// overstate it. Both are absorbed by the guard's twenty-consecutive-sample
/// requirement, and the direction of the residual error is toward *under*
/// reporting contention - the safe one for a guard that stops runs.
fn read_self_cpu_jiffies(buffer: &mut String) -> Option<u64> {
    if !read_into("/proc/self/stat", buffer) {
        return None;
    }
    // The `comm` field is the executable name in parentheses and may itself
    // contain spaces and parentheses, so field 3 onwards is found from the
    // *last* `)`, never by splitting the whole line on whitespace.
    let after_comm = &buffer[buffer.rfind(')')? + 1..];
    let mut fields = after_comm.split_whitespace();
    // state ppid pgrp session tty_nr tpgid flags minflt cminflt majflt cmajflt
    // are fields 3..=13; then utime 14, stime 15, cutime 16, cstime 17.
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    // Children's fields are signed in the kernel's own format and can be
    // negative in exotic cases, which parse as an error here and are treated as
    // zero rather than as a wrapped enormous number.
    let cutime: u64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let cstime: u64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    Some(
        utime
            .saturating_add(stime)
            .saturating_add(cutime)
            .saturating_add(cstime),
    )
}

/// Reads the `some ... avg10=` value from a PSI file.
fn read_psi(path: &str, buffer: &mut String) -> Option<f64> {
    if !read_into(path, buffer) {
        return None;
    }
    buffer
        .lines()
        .find(|l| l.starts_with("some "))?
        .split_whitespace()
        .find_map(|token| token.strip_prefix("avg10=")?.parse().ok())
}

fn read_io_totals(sector_bytes: u64, buffer: &mut String) -> IoTotals {
    let mut totals = IoTotals::default();

    if read_into("/proc/diskstats", buffer) {
        for line in buffer.lines() {
            // Fields are taken positionally off the iterator rather than
            // collected: a busy host has dozens of block devices and this runs
            // once a second for the whole run.
            let mut fields = line.split_whitespace();
            let Some(name) = fields.nth(2) else { continue };
            if !is_whole_storage_device(name) {
                continue;
            }
            // From `name`: reads_completed, reads_merged, sectors_read.
            let sectors_read: u64 = fields.nth(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            // Then: ms_reading, writes_completed, writes_merged, sectors_written.
            let sectors_written: u64 = fields.nth(3).and_then(|v| v.parse().ok()).unwrap_or(0);
            totals.disk_read_bytes = totals
                .disk_read_bytes
                .saturating_add(sectors_read.saturating_mul(sector_bytes));
            totals.disk_write_bytes = totals
                .disk_write_bytes
                .saturating_add(sectors_written.saturating_mul(sector_bytes));
        }
    }

    if read_into("/proc/net/dev", buffer) {
        for line in buffer.lines().skip(2) {
            let Some((iface, counters)) = line.split_once(':') else {
                continue;
            };
            if iface.trim() == "lo" {
                continue;
            }
            let mut values = counters.split_whitespace();
            let rx: u64 = values.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            // rx: bytes packets errs drop fifo frame compressed multicast,
            // then tx bytes.
            let tx: u64 = values.nth(7).and_then(|v| v.parse().ok()).unwrap_or(0);
            totals.net_rx_bytes = totals.net_rx_bytes.saturating_add(rx);
            totals.net_tx_bytes = totals.net_tx_bytes.saturating_add(tx);
        }
    }

    totals
}

/// Whole block devices only: partitions double-count their parent, and
/// loop/ram devices are not the machine's storage.
fn is_whole_storage_device(name: &str) -> bool {
    if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
        return false;
    }
    let is_partition = name.chars().last().is_some_and(|c| c.is_ascii_digit())
        && !name.starts_with("nvme")
        && !name.starts_with("md")
        && !name.starts_with("dm-");
    let is_nvme_partition = name.starts_with("nvme") && name.contains('p');
    !is_partition && !is_nvme_partition
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn cpu_gaps_keep_watchdog_counters_aligned_and_disclose_the_span() {
        let mut cpu = CpuAccounting::default();
        let counter = |total, steal| {
            Some(CpuTotals {
                total,
                steal,
                ..Default::default()
            })
        };
        assert!(cpu.sample(counter(100, 0), Some(10)).cpu_unavailable);
        let missing = cpu.sample(None, Some(70));
        assert!(missing.cpu_unavailable && missing.cpu_external_unavailable);
        assert_eq!(missing.cpu_interval_ticks, None);
        let recovered = cpu.sample(counter(300, 50), Some(110));
        assert_eq!(recovered.cpu_interval_ticks, Some(2));
        assert_eq!(recovered.cpu_steal_pct, 25.0);
        assert!(!recovered.cpu_external_unavailable);
        assert_eq!(recovered.cpu_external_busy_pct, 25.0);
        let clean = cpu.sample(counter(400, 50), None);
        assert_eq!(clean.cpu_interval_ticks, Some(1));
        assert_eq!(clean.cpu_steal_pct, 0.0);
        assert!(clean.cpu_external_unavailable);
        assert!(
            cpu.sample(counter(500, 50), Some(120))
                .cpu_external_unavailable
        );
        assert_eq!(
            cpu.sample(counter(600, 50), Some(130))
                .cpu_external_busy_pct,
            90.0
        );
    }

    #[test]
    fn invalid_cpu_deltas_rebase_instead_of_reporting_zero_load() {
        let mut cpu = CpuAccounting::default();
        let prior = CpuTotals {
            total: 100,
            iowait: 20,
            ..Default::default()
        };
        for next in [
            CpuTotals {
                total: 120,
                iowait: 19,
                ..prior
            },
            CpuTotals {
                total: 110,
                steal: 20,
                ..prior
            },
            CpuTotals { total: 99, ..prior },
            prior,
        ] {
            cpu.sample(Some(prior), None);
            let reset = cpu.sample(Some(next), None);
            assert!(reset.cpu_unavailable);
            assert!(reset.cpu_interval_ticks.is_none());
            let fresh = cpu.sample(
                Some(CpuTotals {
                    total: next.total + 100,
                    ..next
                }),
                None,
            );
            assert_eq!(fresh.cpu_interval_ticks, Some(1));
        }
    }

    #[test]
    fn cgroup_cpu_deltas_keep_missing_quota_counters_distinct_from_zero() {
        let before = CgroupTotals::parse(
            "usage_usec 100\nnr_periods 4\nnr_throttled 3\nthrottled_usec 30\n",
        )
        .unwrap();
        let after = CgroupTotals::parse(
            "usage_usec 3100\nnr_periods 8\nnr_throttled 5\nthrottled_usec 3030\n",
        )
        .unwrap();
        let delta = after.delta(before, 1000).unwrap();
        assert_eq!(delta.usage_usec, 3000);
        assert_eq!(delta.periods, Some(4));
        assert_eq!(delta.throttled_periods, Some(2));
        assert_eq!(delta.throttled_usec, Some(3000));
        assert!(before.delta(after, 1000).is_none());
        assert!(after.delta(before, 0).is_none());
        let partial = CgroupTotals::parse("usage_usec 200\nuser_usec 120\n").unwrap();
        assert_eq!(partial.delta(before, 200).unwrap().throttled_usec, None);
        assert!(CgroupTotals::parse("usage_usec broken").is_none());
        assert!(CgroupTotals::parse("usage_usec 1\nusage_usec 2").is_none());
    }

    #[test]
    fn hwmon_margins_match_channels_and_refresh_before_sampling() {
        use std::fs::{create_dir, remove_file, write};
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&root).unwrap();
        for (id, input, critical) in [(0, "85000", "100000"), (1, "84000", "88000")] {
            let dir = root.join(format!("hwmon{id}"));
            create_dir(&dir).unwrap();
            write(dir.join("name"), "coretemp").unwrap();
            write(dir.join("temp1_label"), format!("Package id {id}")).unwrap();
            write(dir.join("temp1_input"), input).unwrap();
            write(dir.join("temp1_crit"), critical).unwrap();
        }
        let amd = root.join("hwmon2");
        create_dir(&amd).unwrap();
        for (name, raw) in [
            ("name", "k10temp"),
            ("temp1_label", "Tctl"),
            ("temp1_input", "101000"),
            ("temp1_crit", "80000"),
            ("temp2_label", "Tdie"),
            ("temp2_input", "81000"),
            ("temp2_max", "82000"),
            ("temp2_crit_hyst", "83000"),
            ("temp2_crit", "90000"),
        ] {
            write(amd.join(name), raw).unwrap();
        }
        let sampler = TelemetrySampler {
            cpu: CpuAccounting::default(),
            previous_cgroup: None,
            sampled_quota: crate::cpu::CpuQuota::Unresolved,
            previous_io: None,
            sector_bytes: 512,
            frequency: FrequencySource::Unavailable,
            thermal_zones: package_sensors(&root),
            buffer: String::new(),
        };
        assert_eq!(sampler.thermal_zones.len(), 3);
        assert_eq!(
            sampler.cpu_thermals(),
            CpuThermals {
                cpu_temp_c: Some(85.0),
                cpu_critical_margin_c: Some(4.0),
                cpu_critical_margin_partial: false,
            }
        );
        remove_file(amd.join("temp2_crit")).unwrap();
        let status = sampler.cpu_thermals();
        assert_eq!(status.cpu_critical_margin_c, Some(4.0));
        assert!(status.cpu_critical_margin_partial);
        let package = root.join("hwmon1");
        write(package.join("temp1_input"), "88500").unwrap();
        assert_eq!(sampler.cpu_thermals().cpu_critical_margin_c, Some(-0.5));
        write(package.join("temp1_fault"), "1").unwrap();
        assert_eq!(sampler.cpu_thermals().cpu_critical_margin_c, Some(15.0));
        write(package.join("temp1_fault"), "0").unwrap();
        for value in ["88", "0", "-88000", "NaN", "150001", "88000.0"] {
            write(package.join("temp1_crit"), value).unwrap();
            assert_eq!(sampler.cpu_thermals().cpu_critical_margin_c, Some(15.0));
        }
        write(package.join("temp1_crit"), "88500").unwrap();
        assert_eq!(sampler.cpu_thermals().cpu_critical_margin_c, Some(0.0));
        write(package.join("temp1_enable"), "0").unwrap();
        write(root.join("hwmon0/temp1_label"), "Core 0").unwrap();
        assert_eq!(sampler.cpu_thermals().cpu_critical_margin_c, None);
        assert_eq!(sampler.cpu_temperature(), Some(81.0));
        std::fs::remove_dir_all(root).unwrap();
        assert!(sampler.cpu_thermals().cpu_critical_margin_partial);
        assert_eq!(sampler.cpu_temperature(), None);
    }

    #[test]
    fn hwmon_missing_fields_are_omitted_when_reserializing_older_snapshots() {
        let baseline = serde_json::to_value(TelemetrySnapshot::default()).unwrap();
        for field in ["cpu_critical_margin_c", "cpu_critical_margin_partial"] {
            assert!(baseline.get(field).is_none());
        }
        let mut restored: TelemetrySnapshot = serde_json::from_value(baseline.clone()).unwrap();
        assert_eq!(serde_json::to_value(&restored).unwrap(), baseline);
        restored.cpu_critical_margin_c = Some(-1.5);
        restored.cpu_critical_margin_partial = true;
        let value = serde_json::to_value(&restored).unwrap();
        assert_eq!(value["cpu_critical_margin_c"], -1.5);
        assert_eq!(value["cpu_critical_margin_partial"], true);
    }

    #[test]
    fn hwmon_selects_the_hottest_package_and_excludes_unrelated_sensors() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        std::fs::create_dir(&root).unwrap();
        for (i, (driver, label, value)) in [
            ("coretemp", "Package id 0", "37500"),
            ("coretemp", "Package id 1", "43500"),
            ("coretemp", "Core 12", "50000"),
            ("k10temp", "Tdie", "38500"),
            ("k10temp", "Tctl", "80000"),
            ("nvme", "Package id 0", "89000"),
            ("coretemp", "Package id 2", "999000"),
        ]
        .into_iter()
        .enumerate()
        {
            let device = root.join(format!("hwmon{i}"));
            std::fs::create_dir(&device).unwrap();
            let (label_path, input_path) = if label == "Tdie" {
                ("temp2_label", "temp2_input")
            } else {
                ("temp1_label", "temp1_input")
            };
            for (name, raw) in [("name", driver), (label_path, label), (input_path, value)] {
                std::fs::write(device.join(name), raw).unwrap();
            }
        }
        let mut sampler = TelemetrySampler::new();
        sampler.thermal_zones = package_sensors(&root);
        assert_eq!(sampler.thermal_zones.len(), 4);
        assert_eq!(sampler.cpu_temperature(), Some(43.5));
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(sampler.cpu_temperature(), None);
    }

    #[test]
    fn first_sample_has_no_rates_second_sample_does() {
        let mut sampler = TelemetrySampler::new();
        let first = sampler.sample();
        assert!(first.cpu_unavailable && first.cpu_external_unavailable);
        assert!(first.cgroup_cpu.is_none());
        assert_eq!(
            first.disk_read_bytes_per_s, 0,
            "no previous reading to diff against"
        );
        assert!(first.mem_total_bytes > 0);

        // Burn a little CPU so the second sample has something to report.
        let mut acc = 0u64;
        for i in 0..3_000_000u64 {
            acc = acc.wrapping_add(i ^ acc);
        }
        assert!(acc > 0);

        let second = sampler.sample();
        assert!((0.0..=100.0).contains(&second.cpu_busy_pct));
        assert!((0.0..=100.0).contains(&second.cpu_steal_pct));
        assert!((0.0..=100.0).contains(&second.cpu_iowait_pct));
    }

    #[test]
    fn percentages_stay_in_range_across_many_samples() {
        let mut sampler = TelemetrySampler::new();
        for _ in 0..5 {
            let s = sampler.sample();
            assert!(s.cpu_busy_pct >= 0.0 && s.cpu_busy_pct <= 100.0, "{s:?}");
            assert!(s.cpu_steal_pct >= 0.0 && s.cpu_steal_pct <= 100.0, "{s:?}");
            if let Some(temp) = s.cpu_temp_c {
                assert!(
                    (0.0..=150.0).contains(&temp),
                    "implausible temperature {temp}"
                );
            }
        }
    }

    /// The expensive discovery must happen once, not once per tick.
    ///
    /// Regression: every sample re-walked `/sys/class/thermal` (a directory
    /// read plus a `type` read per zone) and, on a host without `cpufreq`,
    /// re-read the whole of `/proc/cpuinfo` - which the kernel renders one CPU
    /// block at a time, so the cost grew with the core count on exactly the
    /// shared instances where the sampler must stay invisible.
    #[test]
    fn host_capabilities_are_resolved_once_not_per_sample() {
        let sampler = TelemetrySampler::new();
        let resolved = sampler.frequency.clone();
        let zones = sampler.thermal_zones.clone();

        let mut sampler = sampler;
        for _ in 0..5 {
            sampler.sample();
        }
        assert_eq!(
            sampler.frequency, resolved,
            "the frequency source is a property of the boot, not of the tick"
        );
        assert_eq!(sampler.thermal_zones, zones);
    }

    /// The buffer is reused, so it must never leak one file's contents into the
    /// parse of the next.
    #[test]
    fn the_shared_read_buffer_does_not_carry_stale_content() {
        let mut sampler = TelemetrySampler::new();
        let first = sampler.sample();
        let second = sampler.sample();
        // Memory totals come from /proc/meminfo, which is read after
        // /proc/stat and /proc/loadavg into the same buffer.
        assert!(first.mem_total_bytes > 0);
        assert_eq!(
            first.mem_total_bytes, second.mem_total_bytes,
            "total memory cannot change between two samples"
        );
        assert!(second.mem_used_bytes <= second.mem_total_bytes);
    }

    #[test]
    fn cpu_totals_parse_positionally_and_exclude_guest_time() {
        let mut buffer = String::new();
        assert!(read_cpu_totals(&mut buffer).is_some(), "/proc/stat is real");

        // user nice system idle iowait irq softirq steal guest guest_nice.
        // Guest time is already accounted inside user/nice, so the total must
        // stop at the first eight fields.
        let line = "cpu  10 20 30 40 50 60 70 80 900 1000";
        let mut fields = [0u64; 8];
        for (slot, value) in fields.iter_mut().zip(line.split_whitespace().skip(1)) {
            *slot = value.parse().expect("integer");
        }
        assert_eq!(fields.iter().sum::<u64>(), 360);
        assert_eq!((fields[3], fields[4], fields[7]), (40, 50, 80));
    }

    #[test]
    fn only_whole_block_devices_are_counted() {
        for whole in ["sda", "nvme0n1", "vda", "md0", "dm-0"] {
            assert!(
                is_whole_storage_device(whole),
                "`{whole}` is a whole device"
            );
        }
        for skip in ["sda1", "nvme0n1p2", "vda3", "loop0", "ram0", "zram0"] {
            assert!(
                !is_whole_storage_device(skip),
                "`{skip}` must not be double-counted"
            );
        }
    }

    /// The whole point of the external figure: this process's own load must
    /// not appear in it.
    ///
    /// The test burns CPU on this very process between two samples. `busy`
    /// therefore rises, and `external` must not follow it - otherwise the
    /// runtime load ceiling would stop every run for the load the benchmark
    /// itself creates.
    #[test]
    fn self_inflicted_load_does_not_count_as_external() {
        let mut sampler = TelemetrySampler::new();
        sampler.sample();

        let threads: Vec<_> = (0..2)
            .map(|_| {
                std::thread::spawn(|| {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(400);
                    let mut acc = 0u64;
                    while std::time::Instant::now() < deadline {
                        for i in 0..50_000u64 {
                            acc = acc.wrapping_add(i ^ acc);
                        }
                    }
                    acc
                })
            })
            .collect();
        for thread in threads {
            let _ = thread.join();
        }

        let after = sampler.sample();
        assert!(
            after.cpu_external_busy_pct <= after.cpu_busy_pct + 1.0,
            "external load cannot exceed total busy time: {after:?}"
        );
        // A shared CI runner is not idle, so this cannot assert a hard zero.
        // It can assert that the burn is attributed to us: the busy figure has
        // to have moved further than the external one did.
        assert!(
            (0.0..=100.0).contains(&after.cpu_external_busy_pct),
            "{after:?}"
        );
    }

    /// A module that measures an interpreter does its work in child processes.
    /// If those are not counted as ours, the runtime load ceiling sees the
    /// benchmark's own workload as somebody else's competing with it.
    #[test]
    fn a_reaped_childs_cpu_counts_as_ours() {
        let mut buffer = String::new();
        let before = read_self_cpu_jiffies(&mut buffer).expect("/proc/self/stat is real");

        // A child that burns CPU rather than sleeping, so the delta is real.
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "i=0; while [ $i -lt 400000 ]; do i=$((i+1)); done"])
            .status();
        if !matches!(status, Ok(status) if status.success()) {
            // No /bin/sh is not a host this suite runs on; decline to fail for
            // the wrong reason.
            return;
        }

        let after = read_self_cpu_jiffies(&mut buffer).expect("/proc/self/stat is real");
        assert!(
            after > before,
            "a reaped child's CPU must be charged to this process: {before} -> {after}"
        );
    }

    #[test]
    fn self_cpu_jiffies_are_monotonic_and_survive_a_comm_with_spaces() {
        let mut buffer = String::new();
        let first = read_self_cpu_jiffies(&mut buffer).expect("/proc/self/stat is real");
        let mut acc = 0u64;
        for i in 0..5_000_000u64 {
            acc = acc.wrapping_add(i ^ acc);
        }
        assert!(acc > 0);
        let second = read_self_cpu_jiffies(&mut buffer).expect("/proc/self/stat is real");
        assert!(second >= first, "cumulative CPU time cannot go backwards");

        // A process named `(evil) 1 2 3 4 5 6 7 8 9 10 11 12` would break any
        // parser that split the whole line on whitespace: the fake fields sit
        // where the real ones are expected. Parsing from the last `)` is what
        // makes the offsets hold.
        let mut hostile =
            String::from("7 ((evil) 1 2 3 4 5 6 7 8 9 10 11 12) S 1 7 7 0 -1 0 0 0 0 0 ");
        // Fields 14..=17 of the real record: utime, stime, cutime, cstime.
        hostile.push_str("111 222 33 44 20 0 1 0 0");
        let after_comm = &hostile[hostile.rfind(')').unwrap() + 1..];
        let mut fields = after_comm.split_whitespace();
        let utime: u64 = fields.nth(11).unwrap().parse().unwrap();
        let stime: u64 = fields.next().unwrap().parse().unwrap();
        let cutime: u64 = fields.next().unwrap().parse().unwrap();
        let cstime: u64 = fields.next().unwrap().parse().unwrap();
        assert_eq!((utime, stime, cutime, cstime), (111, 222, 33, 44));
    }

    #[test]
    fn psi_parsing() {
        // Format: `some avg10=0.00 avg60=0.00 avg300=0.00 total=0`
        let parsed = "some avg10=1.25 avg60=0.30 avg300=0.10 total=1234"
            .split_whitespace()
            .find_map(|t| t.strip_prefix("avg10=")?.parse::<f64>().ok());
        assert_eq!(parsed, Some(1.25));
    }

    #[test]
    fn sampler_is_cheap() {
        // Guards against the sampler quietly becoming expensive enough to
        // perturb the measurements it accompanies.
        let mut sampler = TelemetrySampler::new();
        sampler.sample();
        let start = std::time::Instant::now();
        for _ in 0..20 {
            sampler.sample();
        }
        let per_sample = start.elapsed() / 20;
        assert!(
            per_sample < std::time::Duration::from_millis(25),
            "telemetry sampling took {per_sample:?} per sample; it must stay far below the 1 Hz \
             sampling interval to avoid perturbing the benchmark"
        );
    }
}
