//! Version 3 stores the path observations and timed stream windows. Keep
//! this reconstruction independent of the network client. A change to these
//! bounds or to the meaning of a stream requires a new workload version.

use super::contracts::withheld;
use darcbench_protocol::{
    stats::{metric_outlier_indices, summarize},
    Direction, MetricSample, ModuleResult,
};
use serde::Deserialize;

const CEILING: u64 = 512 << 20;
const BUFFER: u64 = 64 << 10;
// The shortest status accepted by http_status uses a bare LF.
const STATUS_BYTES: u64 = b"HTTP/1.1 200\n".len() as u64;
const REQUEST_DEADLINE_NS: u64 = 60_000_000_000;
const CONNECT: &str = "tcp_connect.mean";
const LATENCY: &str = "context.latency_attempts";
const DOWNLOAD: &str = "context.download_attempts";
const TRANSFER: &str = "context.transfer";
type Issue = (&'static str, &'static str);

#[derive(Deserialize)]
struct Transfer {
    bytes_spent: u64,
    preparation_bytes: u64,
    ceiling_bytes: u64,
    response_overhead_reserve_bytes: u64,
    download_bytes_per_stream: u64,
    parallel_streams: u64,
}

#[derive(Deserialize)]
struct Probe {
    sample: MetricSample,
    response_bytes: u64,
    paths: [Option<Path>; 4],
}

#[derive(Deserialize)]
struct Path {
    dns_ms: f64,
    connect_ms: f64,
    tls_ms: f64,
    ttfb_ms: f64,
    #[serde(rename = "ipv6")]
    _ipv6: bool,
}

#[derive(Deserialize)]
struct Attempt {
    sample: MetricSample,
    response_bytes: u64,
    streams: Vec<Option<Stream>>,
}

#[derive(Deserialize)]
struct Stream {
    timed_bytes: u64,
    received_bytes: u64,
    start_ns: u64,
    end_ns: u64,
    truncated: bool,
    #[serde(rename = "ipv6")]
    _ipv6: bool,
}

// Do not allow a relabelled endpoint to inherit another route's timings.
// Only the v3 producer's fixed order gives the primary TLS and TTFB slot
// and the per-endpoint TCP series their meaning.
fn check_paths(module: &ModuleResult) -> Result<(), Issue> {
    let ctx = &module.context;
    let endpoints = serde_json::json!([
        {"host":"speed.cloudflare.com","operator":"Cloudflare","role":"Throughput"},
        {"host":"one.one.one.one","operator":"Cloudflare","role":"LatencyProbe"},
        {"host":"dns.google","operator":"Google Public DNS","role":"LatencyProbe"},
        {"host":"dns.quad9.net","operator":"Quad9","role":"LatencyProbe"}
    ]);
    if ctx.get("endpoints") != Some(&endpoints) {
        return Err((CONNECT, "context.endpoints"));
    }
    let flag = |key| ctx.get(key).and_then(serde_json::Value::as_bool);
    match (flag("ipv6_available"), flag("reachability_used_ipv6")) {
        (Some(true), Some(_)) | (Some(false), Some(false)) => Ok(()),
        _ => Err((CONNECT, "context.reachability_used_ipv6")),
    }
}

/// Allow for summing independently rounded floating-point milliseconds.
fn fits(elapsed_ms: f64, window_ms: f64) -> bool {
    window_ms.is_finite() && elapsed_ms <= window_ms * (1.0 + 1e-12)
}

pub(super) fn check(module: &ModuleResult, workload: super::Profile) -> Result<(), Issue> {
    let ctx = &module.context;
    check_paths(module)?;
    let transfer = ctx
        .get("transfer")
        .and_then(|v| Transfer::deserialize(v).ok())
        .ok_or((CONNECT, TRANSFER))?;
    let probes = ctx
        .get("latency_attempts")
        .and_then(|v| Vec::<Probe>::deserialize(v).ok())
        .ok_or((CONNECT, LATENCY))?;
    let n = probes.len() as u64;
    let (warmups, measured, _) = super::schedule(workload);
    if probes.len() != warmups + measured
        || probes.iter().take_while(|p| p.sample.warmup).count() != warmups
    {
        return Err((CONNECT, LATENCY));
    }
    // One preparation read, then four probes and five download streams
    // per repetition. Count warm-ups too.
    let reserve = (1 + 9 * n) * BUFFER;
    let wanted = (CEILING.saturating_sub(reserve) / (5 * n)).clamp(1 << 20, 8 << 20);
    if transfer.ceiling_bytes != CEILING
        || transfer.bytes_spent > CEILING
        || !(STATUS_BYTES..=BUFFER).contains(&transfer.preparation_bytes)
        || transfer.parallel_streams != 4
        || transfer.download_bytes_per_stream != wanted
        || transfer.response_overhead_reserve_bytes != reserve
    {
        return Err((CONNECT, TRANSFER));
    }
    let mut spent = transfer.preparation_bytes + verify_probes(module, &probes)?;
    // Four probe metrics share one serial loop. Each download group
    // runs in a separate repetition, with its streams in parallel.
    let mut elapsed_ms: f64 = probes.iter().map(|p| p.sample.duration_ms).sum();
    let downloads = ctx
        .get("download_attempts")
        .and_then(|v| v.as_object())
        .ok_or(("download.single", DOWNLOAD))?;
    if downloads
        .keys()
        .any(|key| !matches!(key.as_str(), "download.single" | "download.multi"))
    {
        return Err(("download.single", DOWNLOAD));
    }
    for (key, count) in [("download.single", 1), ("download.multi", 4)] {
        let Some(records) = downloads.get(key) else {
            if spent == CEILING && module.metric(key).is_none() && withheld(module, key) {
                continue;
            }
            return Err((key, DOWNLOAD));
        };
        let attempts = Vec::<Attempt>::deserialize(records).map_err(|_| (key, DOWNLOAD))?;
        if attempts.len() != probes.len() {
            return Err((key, DOWNLOAD));
        }
        let mut samples = Vec::new();
        for (attempt, probe) in attempts.into_iter().zip(&probes) {
            let rate = recompute_rate(&attempt, count, wanted).ok_or((key, DOWNLOAD))?;
            let sample = attempt.sample;
            if sample.rep != probe.sample.rep
                || sample.warmup != probe.sample.warmup
                || sample.value != rate
                || (!sample.warmup
                    && (rate == 0.0 || sample.duration_ms < 20.0)
                    && !withheld(module, key))
            {
                return Err((key, DOWNLOAD));
            }
            elapsed_ms += sample.duration_ms;
            spent = spent
                .checked_add(attempt.response_bytes)
                .ok_or((key, TRANSFER))?;
            samples.push(sample);
        }
        if !matches_metric(module, key, &samples, Direction::HigherIsBetter) {
            return Err((key, DOWNLOAD));
        }
    }
    if spent != transfer.bytes_spent {
        return Err((CONNECT, TRANSFER));
    }
    if !fits(elapsed_ms, module.duration_ms) {
        return Err(("", "duration_ms"));
    }
    Ok(())
}

/// None is an inconsistent record. Zero is an honest failed attempt.
fn recompute_rate(attempt: &Attempt, count: usize, wanted: u64) -> Option<f64> {
    if attempt.streams.len() != count {
        return None;
    }
    // One complete HTTP 200 header with an exact decimal Content-Length
    // must fit in the opening read alongside the untimed payload.
    let header =
        b"HTTP/1.1 200\r\nContent-Length:\r\n\r\n".len() as u64 + u64::from(wanted.ilog10() + 1);
    let mut timed = 0;
    let mut min_bytes = 0;
    let mut max_bytes = 0;
    let mut end = 0;
    let mut origin = u64::MAX;
    let mut valid = true;
    for slot in &attempt.streams {
        let Some(s) = slot else {
            // A failed request can lose its phase record after consuming
            // some or all of its HTTP allowance.
            max_bytes += wanted + BUFFER;
            valid = false;
            continue;
        };
        let duration = s.end_ns.checked_sub(s.start_ns)?;
        if s.received_bytes > wanted
            || s.timed_bytes > s.received_bytes
            || s.received_bytes - s.timed_bytes > BUFFER - header
            || duration >= REQUEST_DEADLINE_NS
            || s.truncated != (s.received_bytes < wanted)
        {
            return None;
        }
        valid &= !s.truncated && s.timed_bytes >= 512 * 1024 && duration >= 5_000_000;
        origin = origin.min(s.start_ns);
        end = end.max(s.end_ns);
        timed += s.timed_bytes;
        min_bytes += s.received_bytes + header;
        max_bytes += s.timed_bytes + BUFFER;
    }
    if !(min_bytes..=max_bytes).contains(&attempt.response_bytes)
        || (origin != u64::MAX && origin != 0)
        || !fits(end as f64 / 1e6, attempt.sample.duration_ms)
    {
        return None;
    }
    if !valid {
        return Some(0.0);
    }
    let seconds = std::time::Duration::from_nanos(end).as_secs_f64();
    Some(timed as f64 * 8.0 / seconds / 1_000_000.0)
}

fn matches_metric(
    module: &ModuleResult,
    key: &str,
    samples: &[MetricSample],
    direction: Direction,
) -> bool {
    let usable: Vec<_> = samples
        .iter()
        .filter(|s| !s.warmup && s.value > 0.0)
        .map(|s| s.value)
        .collect();
    if usable.len() < 3 {
        return module.metric(key).is_none();
    }
    module.metric(key).is_some_and(|m| {
        m.samples == samples
            && !m.measures_dispersion
            && !m.tail_quantile
            && m.direction == direction
            && m.outliers == metric_outlier_indices(samples, 3.5)
            && summarize(&usable).as_ref() == Some(&m.summary)
    })
}

fn verify_probes(module: &ModuleResult, probes: &[Probe]) -> Result<u64, Issue> {
    let mut spent = 0;
    let mut failed = 0;
    let warmups = probes.iter().take_while(|p| p.sample.warmup).count();
    let mut paths: [Vec<f64>; 4] = Default::default();
    let mut series: [Vec<MetricSample>; 4] = Default::default();
    for (index, probe) in probes.iter().enumerate() {
        let warmup = index < warmups;
        let rep = if warmup { index } else { index - warmups };
        if probe.sample.warmup != warmup
            || probe.sample.rep as usize != rep
            || probe.response_bytes > 4 * BUFFER
            || probe.response_bytes < STATUS_BYTES * probe.paths.iter().flatten().count() as u64
            || (!warmup && probe.sample.duration_ms < 20.0 && !withheld(module, CONNECT))
        {
            return Err((CONNECT, LATENCY));
        }
        spent += probe.response_bytes;
        let mut serial_ms = 0.0;
        for (path, answer) in paths.iter_mut().zip(&probe.paths) {
            let Some(p) = answer else {
                failed += 1;
                continue;
            };
            let phases = [p.dns_ms, p.connect_ms, p.tls_ms, p.ttfb_ms];
            let request_ms: f64 = phases.iter().sum();
            if phases.iter().any(|v| *v < 0.0) || request_ms >= REQUEST_DEADLINE_NS as f64 / 1e6 {
                return Err((CONNECT, LATENCY));
            }
            serial_ms += request_ms;
            if !warmup && p.connect_ms > 0.0 {
                path.push(p.connect_ms);
            }
        }
        if !fits(serial_ms, probe.sample.duration_ms) {
            return Err((CONNECT, LATENCY));
        }
        let median = |phase: fn(&Path) -> f64| {
            let values: Vec<_> = probe
                .paths
                .iter()
                .flatten()
                .map(phase)
                .filter(|v| *v > 0.0)
                .collect();
            summarize(&values).map_or(0.0, |s| s.median)
        };
        let primary = probe.paths[0].as_ref();
        let values = [
            median(|p| p.connect_ms),
            median(|p| p.dns_ms),
            primary.map_or(0.0, |p| p.tls_ms),
            primary.map_or(0.0, |p| p.ttfb_ms),
        ];
        if probe.sample.value != values[0] {
            return Err((CONNECT, LATENCY));
        }
        for (samples, value) in series.iter_mut().zip(values) {
            samples.push(MetricSample {
                value,
                ..probe.sample.clone()
            });
        }
    }
    if module
        .context
        .get("probe_failures")
        .and_then(|v| v.as_u64())
        != Some(failed)
        || module.metric(CONNECT).is_none()
    {
        return Err((CONNECT, LATENCY));
    }
    for (key, samples) in [
        CONNECT,
        "dns_resolve.mean",
        "tls_handshake.mean",
        "ttfb.mean",
    ]
    .into_iter()
    .zip(series)
    {
        if !matches_metric(module, key, &samples, Direction::LowerIsBetter) {
            return Err((key, LATENCY));
        }
    }
    let spreads: Vec<_> = paths
        .iter()
        .filter(|p| p.len() >= 3)
        .filter_map(|p| summarize(p).map(|s| s.stddev))
        .collect();
    let jitter = module.metric("tcp_connect.jitter");
    if jitter.map(|m| &m.summary) != summarize(&spreads).as_ref()
        || jitter.is_some_and(|m| {
            !m.measures_dispersion
                || !m.samples.is_empty()
                || m.direction != Direction::LowerIsBetter
        })
    {
        return Err(("tcp_connect.jitter", LATENCY));
    }
    Ok(spent)
}
