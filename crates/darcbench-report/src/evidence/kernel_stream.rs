//! Frozen CPU v1/v2/v3 and memory v3/v4 observation order. A failed kernel does not
//! return its plan. Check what the rates, clocks and inventory still imply.

use darcbench_protocol::{events::ModuleSampleEvent, stats::summarize, Profile};

use super::{close_positive, schedule};

pub(super) const CPU: [(&str, &str, f64); 5] = [
    ("crypto_sha256", "MiB/s", 1.0),
    ("compress_deflate", "MiB/s", 0.5),
    ("json_roundtrip", "ops/s", 1.0),
    ("integer_sort", "Melem/s", 262_144.0 / 1e6),
    ("float_matmul", "MFLOP/s", 4_194_304.0 / 1e6),
];

pub(super) const BANDWIDTH: [(&str, u64); 6] = [
    ("sequential_read", 1),
    ("sequential_write", 1),
    ("sequential_copy", 2),
    ("triad", 3),
    ("random_read", 1),
    ("cache_read", 1),
];

pub(super) const GRANULE: u64 = 4096;
pub(super) const MAX_BYTES: u64 = 512 << 20;
pub(super) const STEPS: u64 = 1 << 16;
pub(super) const STABILITY_BOUND: f64 = 0.15;
pub(super) const MAX_BATCH: u64 = 1 << 24;

#[derive(Clone, Copy)]
pub(super) enum Kernel {
    Cpu,
    Memory,
}

impl Kernel {
    fn series(self) -> usize {
        match self {
            Self::Cpu => CPU.len() * 2,
            Self::Memory => BANDWIDTH.len() * 2 + 1,
        }
    }

    pub(super) fn limit(self, profile: Profile) -> usize {
        let (warm, base, _) = schedule(profile);
        self.series() * (warm + base + if adaptive(profile) { base } else { 0 })
    }

    fn shape(self, index: usize) -> (&'static str, &'static str, f64) {
        match self {
            Self::Cpu => CPU[index / 2],
            Self::Memory => match BANDWIDTH.get(index / 2) {
                Some(&(name, streams)) => (name, "MiB/s", (GRANULE * streams) as f64 / 1_048_576.0),
                None => ("latency_random", "ns", STEPS as f64),
            },
        }
    }

    fn units(sample: &ModuleSampleEvent, scale: f64) -> f64 {
        let work = if sample.unit == "ns" {
            sample.duration_ms * 1e6 / sample.value
        } else {
            sample.duration_ms * sample.value / 1000.0
        };
        work / scale
    }

    /// A worker completes at least one unit per iteration or pass. Even
    /// without the worker or buffer plan, a small aggregate proves the
    /// search did not stop merely because it reached the maximum batch.
    pub(super) fn proves_uncapped(self, sample: &ModuleSampleEvent) -> bool {
        let Some((key, _)) = sample.metric_key.split_once('.') else {
            return false;
        };
        (0..self.series()).step_by(2).any(|i| {
            let (name, unit, scale) = self.shape(i);
            name == key
                && sample.unit == unit
                && Self::units(sample, scale).round() < MAX_BATCH as f64
        })
    }

    pub(super) fn matches_prefix(
        self,
        profile: Profile,
        workers: Option<usize>,
        mut samples: &[ModuleSampleEvent],
    ) -> bool {
        let (warm, base, _) = schedule(profile);
        for index in 0..self.series() {
            if samples.is_empty() {
                return true;
            }
            let multi = index % 2 == 1;
            let threads = if multi { workers } else { Some(1) };
            let (name, unit, scale) = self.shape(index);
            let key = format!("{name}.{}", if multi { "multi" } else { "single" });
            // Without a buffer plan a bandwidth observation only
            // identifies the product of pages and passes per worker.
            let limit = match (threads, unit) {
                (None, _) => u64::MAX,
                (Some(_), "MiB/s") if matches!(self, Self::Memory) => {
                    MAX_BATCH * (MAX_BYTES / GRANULE)
                }
                _ => MAX_BATCH,
            };
            let count = warm + base;
            let extend = if adaptive(profile) && samples.len() > count {
                let first: Vec<_> = samples[warm..count].iter().map(|s| s.value).collect();
                summarize(&first).is_some_and(|stats| stats.is_unstable(STABILITY_BOUND))
            } else {
                false
            };
            let length = count + if extend { base } else { 0 };
            let (series, rest) = samples.split_at(length.min(samples.len()));
            let mut batch = None;
            for (rep, s) in series.iter().enumerate() {
                if s.metric_key != key
                    || s.unit != unit
                    || s.rep as usize != rep
                    || s.warmup != (rep < warm)
                    || s.value <= 0.0
                    || s.duration_ms <= 0.0
                {
                    return false;
                }
                // The earlier dynamic worker plans only prove an integer
                // aggregate. Fixed plans also prove per-worker alignment.
                let n = Self::units(s, scale) / threads.unwrap_or(1) as f64;
                let integer = n.round() as u64;
                if !(1..=limit).contains(&integer)
                    || !close_positive(n, integer as f64)
                    || *batch.get_or_insert(integer) != integer
                {
                    return false;
                }
            }
            samples = rest;
        }
        samples.is_empty()
    }
}

pub(super) fn adaptive(profile: Profile) -> bool {
    matches!(profile, Profile::Standard | Profile::Deep)
}
