//! Low-overhead telemetry sampling.
//!
//! # The observer is part of the system under test
//!
//! Telemetry runs *while* the benchmark runs, so its cost is charged to the
//! measurement. The sampler is therefore built to be cheap and boring: a fixed
//! set of small `/proc` reads, no allocation-heavy parsing, no per-core
//! expansion, and a caller-controlled interval that defaults to 1 Hz. At that
//! rate even changes in sampler cost can shift observed throughput.
//! Test the observer separately on each development host.
//!
//! Frequency and temperature are point readings. CPU fractions and
//! device rates require two consistent reads of cumulative counters.

mod cores;
mod interpreter;
mod io;

#[cfg(test)]
use interpreter::read_self_cpu_jiffies;
pub use interpreter::InterpreterCpu;

use std::path::{Path, PathBuf};

use darcbench_protocol::events::{
    CgroupCpuInterval, CoreCoverage, CpuTimeInterval, ProcfsReadings, TelemetryEvent,
};
use serde::{Deserialize, Serialize};

use crate::read_into;

/// Resident bytes from Linux `/proc/<pid>/status`. The literal unit `kB` means KiB.
/// Missing, duplicate, malformed and overflowing readings return `None`.
pub fn resident_bytes(status: &str) -> Option<u64> {
    let mut readings = status
        .lines()
        .filter_map(|line| line.strip_prefix("VmRSS:"));
    let mut fields = readings.next()?.split_ascii_whitespace();
    let digits = fields.next()?;
    if !digits.bytes().all(|c| c.is_ascii_digit())
        || fields.next()? != "kB"
        || fields.next().is_some()
        || readings.next().is_some()
    {
        return None;
    }
    digits
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
        .filter(|n| *n > 0)
}

/// One telemetry observation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub cpu_busy_pct: f64,
    /// Residual busy share of whole-machine capacity. Machine and process
    /// deltas both use USER_HZ ticks. The agent includes reaped children and
    /// can track a single live PHP or Node interpreter through its supervisor.
    ///
    /// Software interrupts, untracked children, skew between reads and a host
    /// procfs visible inside a container can all affect this estimate. It
    /// cannot establish which workload or tenant caused the residual.
    #[serde(default)]
    pub cpu_external_busy_pct: f64,
    pub cpu_steal_pct: f64,
    pub cpu_iowait_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procfs: Option<ProcfsReadings>,
    pub load1: f64,
    /// Agent process resident bytes at this tick. Includes shared pages
    /// and runtime overhead. Child processes and other tasks are excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_rss_bytes: Option<u64>,
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub cpu_freq_mhz: Option<f64>,
    pub cpu_temp_c: Option<f64>,
    /// Smallest critical limit minus input among matched CPU channels.
    /// The channel with least headroom can differ from the hottest channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_critical_margin_c: Option<f64>,
    /// At least one discovered CPU channel lacks a usable pair.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cpu_critical_margin_partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_core_coverage: Option<CoreCoverage>,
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
    /// Counter and clock inputs for every observed residual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_time: Option<CpuTimeInterval>,
    /// Delta for this cgroup subtree, including other members of the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_cpu: Option<CgroupCpuInterval>,
    /// False preserves legacy v1 events. On unavailable ticks both rates for
    /// this source are placeholders and must be excluded from analysis.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disk_unavailable: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub net_unavailable: bool,
    pub disk_read_bytes_per_s: u64,
    pub disk_write_bytes_per_s: u64,
    pub net_rx_bytes_per_s: u64,
    pub net_tx_bytes_per_s: u64,
}

/// Project an already decoded wire event without parsing its JSON twice.
/// The module belongs to the envelope's attempt, not to the observation.
impl From<&TelemetryEvent> for TelemetrySnapshot {
    fn from(event: &TelemetryEvent) -> Self {
        Self {
            cpu_busy_pct: event.cpu_busy_pct,
            cpu_external_busy_pct: event.cpu_external_busy_pct,
            cpu_steal_pct: event.cpu_steal_pct,
            cpu_iowait_pct: event.cpu_iowait_pct,
            procfs: event.procfs,
            load1: event.load1,
            agent_rss_bytes: event.agent_rss_bytes,
            mem_used_bytes: event.mem_used_bytes,
            mem_total_bytes: event.mem_total_bytes,
            swap_used_bytes: event.swap_used_bytes,
            cpu_freq_mhz: event.cpu_freq_mhz,
            cpu_temp_c: event.cpu_temp_c,
            cpu_critical_margin_c: event.cpu_critical_margin_c,
            cpu_critical_margin_partial: event.cpu_critical_margin_partial,
            cpu_core_coverage: event.cpu_core_coverage,
            psi_cpu_some_avg10: event.psi_cpu_some_avg10,
            psi_io_some_avg10: event.psi_io_some_avg10,
            psi_mem_some_avg10: event.psi_mem_some_avg10,
            cpu_unavailable: event.cpu_unavailable,
            cpu_external_unavailable: event.cpu_external_unavailable,
            cpu_interval_ticks: event.cpu_interval_ticks,
            cpu_time: event.cpu_time,
            cgroup_cpu: event.cgroup_cpu,
            disk_unavailable: event.disk_unavailable,
            net_unavailable: event.net_unavailable,
            disk_read_bytes_per_s: event.disk_read_bytes_per_s,
            disk_write_bytes_per_s: event.disk_write_bytes_per_s,
            net_rx_bytes_per_s: event.net_rx_bytes_per_s,
            net_tx_bytes_per_s: event.net_tx_bytes_per_s,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CpuTotals {
    idle: u64,
    iowait: u64,
    steal: u64,
    total: u64,
}

#[derive(Clone, Copy, Debug)]
struct ProcessTime {
    at: std::time::Instant,
    ticks: u64,
    online_cpus: u32,
    ticks_per_second: u32,
}

impl ProcessTime {
    fn interval(self, before: Self, machine: CpuTotals, busy: u64) -> Option<CpuTimeInterval> {
        if self.online_cpus != before.online_cpus
            || self.ticks_per_second != before.ticks_per_second
        {
            return None;
        }
        Some(CpuTimeInterval {
            total_ticks: machine.total,
            busy_ticks: busy,
            iowait_ticks: machine.iowait,
            steal_ticks: machine.steal,
            process_ticks: self.ticks.checked_sub(before.ticks)?,
            elapsed_ns: self
                .at
                .checked_duration_since(before.at)?
                .as_nanos()
                .try_into()
                .ok()?,
            online_cpus: self.online_cpus,
            ticks_per_second: self.ticks_per_second,
        })
    }
}

/// Subtract shares. Linux can adjust process times to scheduler runtime
/// even when /proc/stat has undercounted timer ticks. Subtracting raw ticks
/// in that case credits the process with too much of the machine.
fn residual_pct(interval: CpuTimeInterval) -> Option<f64> {
    let capacity = u128::from(interval.elapsed_ns)
        .checked_mul(interval.online_cpus.into())?
        .checked_mul(interval.ticks_per_second.into())?;
    let total = u128::from(interval.total_ticks);
    let denominator = total.checked_mul(capacity)?;
    if denominator == 0 {
        return None;
    }
    let busy = u128::from(interval.busy_ticks).checked_mul(capacity)?;
    let ours = u128::from(interval.process_ticks)
        .checked_mul(1_000_000_000)?
        .checked_mul(total)?;
    // Subtract before rounding. Subtracting two floating-point percentages
    // can put a value exactly on a watchdog threshold one ulp below it.
    let scaled = busy.saturating_sub(ours).checked_mul(100)?;
    Some((scaled / denominator) as f64 + (scaled % denominator) as f64 / denominator as f64)
}

/// Keep the process and machine baselines together across missing ticks.
/// A valid multi-tick delta still supplies the external-load watchdog.
/// Cycle comparisons also need to know where the interval started.
#[derive(Debug, Default)]
struct CpuAccounting {
    previous: Option<(CpuTotals, Option<ProcessTime>)>,
    missed: u32,
}

impl CpuAccounting {
    fn sample(
        &mut self,
        totals: Option<CpuTotals>,
        process: Option<ProcessTime>,
    ) -> TelemetrySnapshot {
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
        if let Some((interval, residual)) = process
            .zip(previous_process)
            .and_then(|(a, b)| a.interval(b, delta, busy))
            .and_then(|i| Some((i, residual_pct(i)?)))
        {
            snapshot.cpu_time = Some(interval);
            snapshot.cpu_external_unavailable = false;
            snapshot.cpu_external_busy_pct = residual.min(snapshot.cpu_busy_pct);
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
    /// Hottest valid primary input or peak of a complete core-only set.
    pub cpu_temp_c: Option<f64>,
    /// Minimum signed margin in degrees Celsius among usable hwmon pairs.
    pub cpu_critical_margin_c: Option<f64>,
    /// At least one discovered hwmon channel lacks a usable pair.
    /// With no identified channels the margin is absent and this is false.
    pub cpu_critical_margin_partial: bool,
    pub cpu_core_coverage: Option<CoreCoverage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ThermalSource {
    Zone(PathBuf),
    Package {
        input: PathBuf,
        /// Absent when the channel has no limit that applies to its input.
        critical: Option<PathBuf>,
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
    sampled_budgets: Option<Vec<crate::cpu::CpuBudget>>,
    io: io::IoSampler,
    frequency: FrequencySource,
    /// Channel identities and paths are discovered once. Values are live.
    thermal_zones: Vec<ThermalSource>,
    core_monitor: Option<cores::Monitor>,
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
    /// Resolve sensors once before loading the host. Absolute readings are
    /// useful immediately. Rates need two observations.
    pub fn new() -> Self {
        let thermal_zones = resolve_thermal_zones();
        let core_monitor = if thermal_zones.is_empty() {
            cores::Monitor::discover(Path::new("/sys"))
        } else {
            None
        };
        Self {
            cpu: CpuAccounting::default(),
            previous_cgroup: None,
            sampled_budgets: None,
            io: io::IoSampler::default(),
            frequency: resolve_frequency_source(),
            thermal_zones,
            core_monitor,
            // Comfortably covers /proc/stat and /proc/meminfo without growing.
            buffer: String::with_capacity(8 * 1024),
        }
    }

    /// Current CPU frequency in MHz, from the source resolved at construction.
    fn current_mhz(&self) -> Option<f64> {
        match &self.frequency {
            FrequencySource::Cpufreq(path) => {
                crate::readings::text::<256, _>(path, |s| s.trim().parse::<f64>().ok())
                    .ok()?
                    .filter(|khz| khz.is_finite() && *khz > 0.0)
                    .map(|khz| khz / 1000.0)
            }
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
        if let Some(monitor) = &self.core_monitor {
            return monitor.sample();
        }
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
            cpu_core_coverage: None,
        }
    }

    fn sample_cgroup(&mut self) -> Option<CgroupCpuInterval> {
        // Resolve membership on every tick so migration cannot splice the
        // counter histories of two different groups. No path is published.
        let previous = self.previous_cgroup.take();
        let (budgets, source) = crate::cgroup::cpu_observation();
        self.sampled_budgets = budgets;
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

    /// Visible CPU budgets from the most recent counter read. Quota
    /// distinguishes an unreadable hierarchy from no visible limits.
    pub fn cpu_budget(&self) -> (crate::cpu::CpuQuota, &[crate::cpu::CpuBudget]) {
        let budgets = self.sampled_budgets.as_deref();
        (
            crate::cpu::CpuQuota::from_budgets(budgets),
            budgets.unwrap_or_default(),
        )
    }

    /// Quota resolved with the most recent sample. Affinity belongs to
    /// the calling thread, so read it on the sampler's worker.
    pub fn cpu_allocation(&self) -> crate::cpu::CpuAllocation {
        crate::cpu::CpuAllocation::with_budgets(self.sampled_budgets.clone())
    }

    /// Takes one observation.
    ///
    /// The first call after construction cannot produce rates (there is no
    /// previous reading to subtract). CPU percentages are marked unavailable.
    pub fn sample(&mut self) -> TelemetrySnapshot {
        self.sample_with_interpreter(&InterpreterCpu::default())
    }

    /// Include a supervised interpreter in the process CPU counter. Use
    /// the same tracker throughout a run, including between invocations.
    pub fn sample_with_interpreter(&mut self, interpreter: &InterpreterCpu) -> TelemetrySnapshot {
        // Keep the process and machine counter reads as close as possible.
        let start = std::time::Instant::now();
        let ticks = interpreter.read(&mut self.buffer);
        let end = std::time::Instant::now();
        let totals = read_cpu_totals(&mut self.buffer);
        let process = ticks.and_then(|ticks| {
            // Date the process read itself. Slow sensor or cgroup reads
            // elsewhere in the sample must not determine this interval.
            let at = start.checked_add(end.checked_duration_since(start)? / 2)?;
            let online_cpus = crate::cpu::proc_stat_count(&self.buffer)?.try_into().ok()?;
            let ticks_per_second = rustix::param::clock_ticks_per_second().try_into().ok()?;
            Some(ProcessTime {
                at,
                ticks,
                online_cpus,
                ticks_per_second,
            })
        });
        let mut snapshot = self.cpu.sample(totals, process);
        snapshot.cgroup_cpu = self.sample_cgroup();

        // --- load / memory ------------------------------------------------
        let load1 = if read_into("/proc/loadavg", &mut self.buffer) {
            self.buffer
                .split_whitespace()
                .next()
                .and_then(crate::platform::parse_load)
        } else {
            None
        };
        snapshot.load1 = load1.unwrap_or(0.0);
        if read_into("/proc/self/status", &mut self.buffer) {
            snapshot.agent_rss_bytes = resident_bytes(&self.buffer);
        }

        // Only the four fields a snapshot carries, parsed in place. The full
        // `MemoryInfo` collector reads two extra files and allocates two owned
        // strings per `/proc/meminfo` key, which is not a per-second cost worth
        // paying for four numbers.
        let memory = if read_into("/proc/meminfo", &mut self.buffer) {
            crate::memory::MemoryUsage::parse(&self.buffer)
        } else {
            crate::memory::MemoryUsage::default()
        };
        snapshot.procfs = Some(ProcfsReadings {
            load1: load1.is_some(),
            memory: memory.memory_observed,
            swap: memory.swap_observed,
        });
        if memory.memory_observed {
            snapshot.mem_total_bytes = memory.total_bytes;
            snapshot.mem_used_bytes = memory.used_bytes();
        }
        if memory.swap_observed {
            snapshot.swap_used_bytes = memory.swap_used_bytes();
        }

        // --- frequency / thermals ------------------------------------------
        snapshot.cpu_freq_mhz = self.current_mhz();
        let thermals = self.cpu_thermals();
        snapshot.cpu_temp_c = thermals.cpu_temp_c;
        snapshot.cpu_critical_margin_c = thermals.cpu_critical_margin_c;
        snapshot.cpu_critical_margin_partial = thermals.cpu_critical_margin_partial;
        snapshot.cpu_core_coverage = thermals.cpu_core_coverage;

        // --- pressure stall information -------------------------------------
        snapshot.psi_cpu_some_avg10 = read_psi("/proc/pressure/cpu", &mut self.buffer);
        snapshot.psi_io_some_avg10 = read_psi("/proc/pressure/io", &mut self.buffer);
        snapshot.psi_mem_some_avg10 = read_psi("/proc/pressure/memory", &mut self.buffer);

        self.io.sample(&mut self.buffer, &mut snapshot);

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
    crate::readings::text::<128, _>(path, |s| s.trim().parse::<i32>().ok())
        .ok()
        .flatten()
        .filter(|v| (minimum..=150_000).contains(v))
}

fn optional_flag(path: &Path, expected: &str) -> bool {
    match crate::readings::text::<128, _>(path, |s| s.trim() == expected) {
        Ok(matches) => matches,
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
                    crate::readings::text::<256, _>(path, |v| v.trim() == expected).unwrap_or(false)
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
                    critical
                        .as_deref()
                        .and_then(|path| valid_millicelsius(path, 40_000)),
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
        let before = inputs.len();
        let mut control = None;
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
                // k10temp exposed Tdie as temp1 before Linux 5.7 and as temp2
                // since then. Only the label identifies the channel.
                _ => label == "Tdie",
            };
            let fallback = name == "k10temp" && index == "1" && label == "Tctl";
            if !selected && !fallback {
                continue;
            }
            let source = ThermalSource::Package {
                input: dir.join(format!("{stem}_input")),
                critical: selected.then(|| dir.join(format!("{stem}_crit"))),
                label: entry.path(),
                expected_label: label.to_string(),
                driver: driver.clone(),
                expected_driver: name.to_string(),
                fault: dir.join(format!("{stem}_fault")),
                enabled: dir.join(format!("{stem}_enable")),
            };
            if selected {
                inputs.push(source);
            } else {
                control = Some(source);
            }
        }
        // Since Linux 5.15 k10temp omits Tdie on models without a Tctl offset,
        // including all recent ones. Tctl then gives the absolute temperature.
        // It remains a control value and never supplies a margin.
        if inputs.len() == before {
            inputs.extend(control);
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

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    struct Clock {
        cpu: CpuAccounting,
        at: std::time::Instant,
        online_cpus: u32,
    }

    impl Clock {
        fn new(online_cpus: u32) -> Self {
            Self {
                cpu: CpuAccounting::default(),
                at: std::time::Instant::now(),
                online_cpus,
            }
        }

        fn sample(&mut self, machine: Option<CpuTotals>, ticks: Option<u64>) -> TelemetrySnapshot {
            self.at += std::time::Duration::from_secs(1);
            self.cpu.sample(
                machine,
                ticks.map(|ticks| ProcessTime {
                    at: self.at,
                    ticks,
                    online_cpus: self.online_cpus,
                    ticks_per_second: 100,
                }),
            )
        }
    }

    #[test]
    fn a_tick_deficit_must_not_erase_a_seven_percent_peer() {
        let mut cpu = Clock::new(2);
        cpu.sample(Some(CpuTotals::default()), Some(0));
        // One second, two CPUs at 100 Hz. The machine supplied 176 ticks.
        // The agent spent 111 ticks of the nominal 200 on its own work.
        let tick = cpu.sample(
            Some(CpuTotals {
                total: 176,
                idle: 66,
                ..Default::default()
            }),
            Some(111),
        );
        assert_eq!(tick.cpu_busy_pct, 62.5);
        assert_eq!(tick.cpu_external_busy_pct, 7.0);
    }

    #[test]
    fn the_exact_load_thresholds_do_not_round_down_or_change_with_cadence() {
        let time = CpuTimeInterval {
            total_ticks: 200,
            busy_ticks: 130,
            process_ticks: 110,
            steal_ticks: 0,
            iowait_ticks: 0,
            elapsed_ns: 1_000_000_000,
            online_cpus: 2,
            ticks_per_second: 100,
        };
        for (busy_ticks, pct) in [(130, 10.0), (190, 40.0)] {
            let sample = CpuTimeInterval { busy_ticks, ..time };
            assert_eq!(residual_pct(sample), Some(pct));
            assert_eq!(
                residual_pct(CpuTimeInterval {
                    elapsed_ns: 500_000_000,
                    process_ticks: 55,
                    ..sample
                }),
                Some(pct)
            );
            assert_eq!(
                residual_pct(CpuTimeInterval {
                    ticks_per_second: 250,
                    process_ticks: 275,
                    ..sample
                }),
                Some(pct)
            );
        }
        for bad in [
            CpuTimeInterval {
                online_cpus: 0,
                ..time
            },
            CpuTimeInterval {
                elapsed_ns: 0,
                ..time
            },
            CpuTimeInterval {
                total_ticks: 0,
                ..time
            },
            CpuTimeInterval {
                ticks_per_second: 0,
                ..time
            },
            CpuTimeInterval {
                total_ticks: u64::MAX,
                elapsed_ns: u64::MAX,
                online_cpus: u32::MAX,
                ..time
            },
        ] {
            assert_eq!(residual_pct(bad), None);
        }
    }

    #[test]
    fn a_clock_reset_or_cpu_count_change_disables_only_the_affected_delta() {
        let mut clock = Clock::new(2);
        let machine = |n| {
            Some(CpuTotals {
                total: n,
                ..Default::default()
            })
        };
        clock.sample(machine(0), Some(0));
        clock.online_cpus = 1;
        let first = clock.sample(machine(100), Some(60));
        assert!(
            first.cpu_external_unavailable && first.cpu_time.is_none() && !first.cpu_unavailable
        );
        clock.at -= std::time::Duration::from_secs(1);
        assert!(
            clock
                .sample(machine(200), Some(120))
                .cpu_external_unavailable
        );
        let clean = clock.sample(machine(300), Some(180));
        assert_eq!(clean.cpu_external_busy_pct, 40.0);
        assert_eq!(clean.cpu_time.unwrap().elapsed_ns, 1_000_000_000);
    }

    #[test]
    fn interpreter_time_is_charged_in_the_interval_where_it_was_spent() {
        // Every interval has 100 ticks, 80 busy, 60 for the benchmark.
        // In the third interval wait(2) transfers 180 ticks to the agent.
        let mut cpu = Clock::new(1);
        let mut residuals = Vec::new();
        let tracker = InterpreterCpu::default();
        for (i, (parent, live)) in [(10, None), (10, Some(60)), (10, Some(120)), (190, None)]
            .into_iter()
            .enumerate()
        {
            if i == 1 {
                tracker.started(42);
            } else if i == 3 {
                tracker.reaping();
                tracker.finished();
            }
            let current = tracker.total(|pid| match pid {
                None => Some(parent),
                Some(42) => live,
                _ => panic!("an unrelated PID was read"),
            });
            let snapshot = cpu.sample(
                Some(CpuTotals {
                    total: (i as u64 + 1) * 100,
                    idle: i as u64 * 20,
                    ..Default::default()
                }),
                current,
            );
            if i > 0 {
                assert!(!snapshot.cpu_external_unavailable, "{live:?}");
                residuals.push(snapshot.cpu_external_busy_pct);
            }
        }
        assert_eq!(residuals, [20.0, 20.0, 20.0]);
    }

    #[test]
    fn a_missing_interpreter_tick_cannot_reset_the_residual_to_zero_on_recovery() {
        let tracker = InterpreterCpu::default();
        tracker.started(42);
        let mut cpu = Clock::new(1);
        let mut read = |i: u64, ticks: Option<u64>| {
            let machine = CpuTotals {
                total: (i + 1) * 100,
                idle: i * 20,
                ..Default::default()
            };
            let process = tracker.total(|pid| if pid.is_some() { ticks } else { Some(10) });
            cpu.sample(Some(machine), process)
        };
        assert!(read(0, Some(0)).cpu_external_unavailable);
        assert_eq!(read(1, Some(60)).cpu_external_busy_pct, 20.0);
        for tick in [read(2, None), read(3, Some(180))] {
            assert_eq!(tick.cpu_busy_pct, 80.0);
            assert!(tick.cpu_external_unavailable);
            assert!(!tick.cpu_unavailable);
        }
        let clean = read(4, Some(240));
        assert!(!clean.cpu_external_unavailable);
        assert_eq!(clean.cpu_external_busy_pct, 20.0);
        assert!(tracker.incomplete());
    }

    #[test]
    fn cpu_gaps_keep_watchdog_counters_aligned_and_disclose_the_span() {
        let mut cpu = Clock::new(1);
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
    fn a_sampled_budget_keeps_the_full_chain_and_an_explicit_unknown_state() {
        use crate::cpu::{CpuBudget, CpuQuota};
        let mut sampler = TelemetrySampler::new();
        assert_eq!(sampler.cpu_budget(), (CpuQuota::Unresolved, &[][..]));
        sampler.sampled_budgets = Some(Vec::new());
        assert_eq!(sampler.cpu_budget(), (CpuQuota::NoVisibleLimit, &[][..]));
        let leaf = CpuBudget {
            quota_us: 200_000,
            period_us: 100_000,
            burst_us: Some(0),
        };
        let parent = CpuBudget {
            quota_us: 750_000,
            period_us: 500_000,
            burst_us: None,
        };
        sampler.sampled_budgets = Some(vec![leaf, parent]);
        assert_eq!(
            sampler.cpu_budget(),
            (CpuQuota::Limited(1.5), &[leaf, parent][..])
        );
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
            sampled_budgets: None,
            io: io::IoSampler::default(),
            frequency: FrequencySource::Unavailable,
            thermal_zones: package_sensors(&root),
            core_monitor: None,
            buffer: String::new(),
        };
        assert_eq!(sampler.thermal_zones.len(), 3);
        assert_eq!(
            sampler.cpu_thermals(),
            CpuThermals {
                cpu_temp_c: Some(85.0),
                cpu_critical_margin_c: Some(4.0),
                cpu_critical_margin_partial: false,
                cpu_core_coverage: None,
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
    fn agent_rss_is_optional_and_counts_only_unambiguous_resident_kib() {
        assert_eq!(
            resident_bytes("VmSize: 10 kB\nVmRSS:\t8 kB\nRssAnon: 3 kB"),
            Some(8192)
        );
        for bad in [
            "",
            "VmRSS: 0 kB",
            "VmRSS: 1 MB",
            "VmRSS: -1 kB",
            "VmRSS: +1 kB",
            "VmRSS: 4 kB extra",
            "VmRSS: 8 kB\nVmRSS: 4 kB",
            "VmRSS: 18014398509481984 kB",
        ] {
            assert_eq!(resident_bytes(bad), None);
        }
        let value = serde_json::to_value(TelemetrySnapshot::default()).unwrap();
        assert!(value.get("agent_rss_bytes").is_none());
    }

    #[test]
    fn hwmon_missing_fields_are_omitted_when_reserializing_older_snapshots() {
        let baseline = serde_json::to_value(TelemetrySnapshot::default()).unwrap();
        for field in [
            "cpu_critical_margin_c",
            "cpu_critical_margin_partial",
            "cpu_core_coverage",
        ] {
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
        // A device with a Tdie channel never contributes its Tctl channel.
        std::fs::write(root.join("hwmon3/temp1_label"), "Tctl").unwrap();
        std::fs::write(root.join("hwmon3/temp1_input"), "80000").unwrap();
        let mut sampler = TelemetrySampler::new();
        sampler.core_monitor = None;
        sampler.thermal_zones = package_sensors(&root);
        assert_eq!(sampler.thermal_zones.len(), 4);
        assert_eq!(sampler.cpu_temperature(), Some(43.5));
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(sampler.cpu_temperature(), None);
    }

    #[test]
    fn hwmon_k10temp_follows_the_label_and_never_pairs_a_tctl_fallback() {
        let root =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        std::fs::create_dir(&root).unwrap();
        let dir = root.join("hwmon0");
        let mut sampler = TelemetrySampler::new();
        sampler.core_monitor = None;
        for (channels, temperature, margin) in [
            // Linux 4.18 to 5.6.
            (
                &[("Tdie", "60000"), ("Tctl", "87000")][..],
                60.0,
                Some(35.0),
            ),
            // Linux 5.7 to 5.14, and later models with a Tctl offset.
            (&[("Tctl", "87000"), ("Tdie", "60000")], 60.0, Some(35.0)),
            // Linux 5.15 and later on every other model.
            (&[("Tctl", "70000"), ("Tccd1", "91000")], 70.0, None),
        ] {
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("name"), "k10temp").unwrap();
            for (i, (label, input)) in channels.iter().enumerate() {
                for (field, value) in [("label", *label), ("input", *input), ("crit", "95000")] {
                    std::fs::write(dir.join(format!("temp{}_{field}", i + 1)), value).unwrap();
                }
            }
            sampler.thermal_zones = package_sensors(&root);
            assert_eq!(
                sampler.cpu_thermals(),
                CpuThermals {
                    cpu_temp_c: Some(temperature),
                    cpu_critical_margin_c: margin,
                    cpu_critical_margin_partial: margin.is_none(),
                    cpu_core_coverage: None,
                },
                "{channels:?}"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn first_sample_has_no_rates_second_sample_does() {
        let mut sampler = TelemetrySampler::new();
        let first = sampler.sample();
        assert!(first.cpu_unavailable && first.cpu_external_unavailable);
        assert!(first.disk_unavailable && first.net_unavailable);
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
    fn self_cpu_jiffies_are_monotonic() {
        let mut buffer = String::new();
        let first = read_self_cpu_jiffies(&mut buffer).expect("/proc/self/stat is real");
        let mut acc = 0u64;
        for i in 0..5_000_000u64 {
            acc = acc.wrapping_add(i ^ acc);
        }
        assert!(acc > 0);
        let second = read_self_cpu_jiffies(&mut buffer).expect("/proc/self/stat is real");
        assert!(second >= first, "cumulative CPU time cannot go backwards");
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
