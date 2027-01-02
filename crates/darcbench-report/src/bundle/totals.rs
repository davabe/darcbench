//! Independent reconstruction from observations, shared by the slice API
//! and signed-log reader. Do not read the producer's summary or counters.

use super::{AgentRss, CgroupCpuSummary, ProcfsSamples, TelemetrySummary};
use darcbench_inventory::TelemetrySnapshot;
use darcbench_protocol::events::{CgroupCpuInterval, CoreCoverage};

/// Endpoints are scheduled ticks, even when the first or last read failed.
#[derive(Default)]
pub(crate) struct RssReadings {
    ticks: usize,
    range: Option<AgentRss>,
}

impl RssReadings {
    pub(crate) fn observe(&mut self, reading: Option<u64>) {
        if let Some(range) = &mut self.range {
            range.last_bytes = reading;
            if let Some(bytes) = reading {
                range.samples += 1;
                range.min_bytes = range.min_bytes.min(bytes);
                range.max_bytes = range.max_bytes.max(bytes);
            }
        } else if let Some(bytes) = reading {
            self.range = Some(AgentRss {
                samples: 1,
                min_bytes: bytes,
                max_bytes: bytes,
                first_bytes: (self.ticks == 0).then_some(bytes),
                last_bytes: reading,
            });
        }
        self.ticks += 1;
    }

    pub(crate) fn finish(self) -> Option<AgentRss> {
        self.range
    }
}

#[derive(Default)]
pub(crate) struct Totals {
    rss: RssReadings,
    cpu: usize,
    external: usize,
    busy_sum: f64,
    steal_sum: f64,
    wait_sum: f64,
    steal_max: f64,
    external_max: f64,
    first_freq: Option<f64>,
    last_freq: Option<f64>,
    procfs: ProcfsSamples,
    procfs_missing: bool,
    load: Option<f64>,
    memory: u64,
    swap: u64,
    cgroup: Option<CgroupCpuSummary>,
    overflow: bool,
    cores: Option<CoreCoverage>,
    temperature: Option<f64>,
    margin: Option<f64>,
    margins: usize,
    partial: bool,
    pressure: Option<f64>,
}

impl Totals {
    pub(crate) fn observe(&mut self, s: &TelemetrySnapshot) {
        if self.rss.ticks == 0 {
            self.first_freq = s.cpu_freq_mhz;
        }
        self.last_freq = s.cpu_freq_mhz;
        self.rss.observe(s.agent_rss_bytes);

        // Add valid readings in their original order, matching f64::sum
        // (including signed zero). Missing counters contribute no weight.
        if !s.cpu_unavailable {
            if self.cpu == 0 {
                self.busy_sum = -0.0;
                self.steal_sum = -0.0;
                self.wait_sum = -0.0;
            }
            self.cpu += 1;
            self.busy_sum += s.cpu_busy_pct;
            self.steal_sum += s.cpu_steal_pct;
            self.wait_sum += s.cpu_iowait_pct;
            self.steal_max = self.steal_max.max(s.cpu_steal_pct);
            if !s.cpu_external_unavailable {
                self.external += 1;
                self.external_max = self.external_max.max(s.cpu_external_busy_pct);
            }
        }

        if let Some(source) = s.procfs {
            self.procfs.load1 += usize::from(source.load1);
            self.procfs.memory += usize::from(source.memory);
            self.procfs.swap += usize::from(source.swap);
        } else {
            self.procfs_missing = true;
        }
        if s.procfs.is_none_or(|flags| flags.load1) {
            self.load = Some(self.load.map_or(s.load1, |old| old.max(s.load1)));
        }
        if s.procfs.is_none_or(|flags| flags.memory) {
            self.memory = self.memory.max(s.mem_used_bytes);
        }
        if s.procfs.is_none_or(|flags| flags.swap) {
            self.swap = self.swap.max(s.swap_used_bytes);
        }
        if let Some(reading) = s.cgroup_cpu.filter(|_| !self.overflow) {
            self.cgroup = cumulative(self.cgroup.take(), reading);
            self.overflow = self.cgroup.is_none();
        }
        if let Some(source) = s.cpu_core_coverage {
            let mut combined = self.cores.unwrap_or(source);
            combined.alarm |= source.alarm;
            combined.at_max |= source.at_max;
            self.cores = Some(combined);
        }
        if let Some(v) = s.cpu_temp_c {
            self.temperature = Some(self.temperature.map_or(v, |old| old.max(v)));
        }
        if let Some(v) = s.cpu_critical_margin_c {
            self.margin = Some(self.margin.map_or(v, |old| old.min(v)));
            self.margins += 1;
        }
        self.partial |= s.cpu_critical_margin_partial;
        if let Some(v) = s.psi_cpu_some_avg10 {
            self.pressure = Some(self.pressure.map_or(v, |old| old.max(v)));
        }
    }

    pub(crate) fn finish(self) -> TelemetrySummary {
        let samples = self.rss.ticks;
        if samples == 0 {
            return TelemetrySummary::default();
        }
        let n = self.cpu.max(1) as f64;
        TelemetrySummary {
            samples,
            cycle_windows: Vec::new(),
            cpu_samples: Some(self.cpu),
            cpu_external_samples: Some(self.external),
            procfs_samples: (!self.procfs_missing).then_some(self.procfs),
            cgroup_cpu: self.cgroup.filter(|c| c.elapsed_usec > 0),
            cpu_busy_pct_mean: self.busy_sum / n,
            cpu_external_busy_pct_max: self.external_max,
            cpu_steal_pct_max: self.steal_max,
            cpu_steal_pct_mean: self.steal_sum / n,
            cpu_iowait_pct_mean: self.wait_sum / n,
            load1_max: self.load.unwrap_or_default(),
            agent_rss: self.rss.finish(),
            mem_used_bytes_max: self.memory,
            swap_used_bytes_max: self.swap,
            cpu_freq_mhz_first: self.first_freq,
            cpu_freq_mhz_last: self.last_freq,
            cpu_temp_c_max: self.temperature,
            cpu_critical_margin_c_min: self.margin,
            cpu_critical_margin_samples: Some(self.margins),
            cpu_critical_margin_partial: self.partial,
            cpu_core_coverage: self.cores,
            psi_cpu_some_avg10_max: self.pressure,
        }
    }
}

/// Overflow in a mandatory clock invalidates all of its intervals. An
/// unavailable optional counter invalidates only that field, permanently.
fn cumulative(
    previous: Option<CgroupCpuSummary>,
    next: CgroupCpuInterval,
) -> Option<CgroupCpuSummary> {
    let Some(old) = previous else {
        return Some(CgroupCpuSummary {
            intervals: 1,
            elapsed_usec: next.elapsed_usec,
            usage_usec: next.usage_usec,
            periods: next.periods,
            throttled_periods: next.throttled_periods,
            throttled_usec: next.throttled_usec,
        });
    };
    let add = |a: Option<u64>, b: Option<u64>| a?.checked_add(b?);
    Some(CgroupCpuSummary {
        intervals: old.intervals + 1,
        elapsed_usec: old.elapsed_usec.checked_add(next.elapsed_usec)?,
        usage_usec: old.usage_usec.checked_add(next.usage_usec)?,
        periods: add(old.periods, next.periods),
        throttled_periods: add(old.throttled_periods, next.throttled_periods),
        throttled_usec: add(old.throttled_usec, next.throttled_usec),
    })
}
