//! Frozen network contracts. Version 3 combined four probe hosts and
//! accepted disjoint download windows. Version 4 uses two documented
//! speed-test services and requires a common timed interval. The verifier
//! never queries an endpoint or imports the client implementation.
pub(crate) mod paths;

use super::contracts::withheld;
use darcbench_protocol::{
    events::ModuleSampleEvent,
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
    pace_ms_per_stream: Option<u64>,
}

#[derive(Deserialize)]
struct Probe {
    sample: MetricSample,
    response_bytes: u64,
    paths: Vec<Option<Path>>,
}

#[derive(Deserialize)]
struct Path {
    dns_ms: f64,
    connect_ms: f64,
    tls_ms: f64,
    ttfb_ms: f64,
    ipv6: bool,
}

#[derive(Deserialize)]
struct Attempt {
    sample: MetricSample,
    response_bytes: u64,
    streams: Vec<Option<Stream>>,
    common_ns: Option<u64>,
}

#[derive(Deserialize)]
struct Stream {
    timed_bytes: u64,
    header_bytes: Option<u64>,
    response_bytes: Option<u64>,
    framing: Option<String>,
    received_bytes: u64,
    start_ns: u64,
    end_ns: u64,
    truncated: bool,
    ipv6: bool,
}

impl Stream {
    /// Bound what the client could have received without retaining reply
    /// contents. The opening buffer can contain payload and chunk framing.
    fn checked_charge(&self, fixed_header: u64) -> Option<u64> {
        let charge = self.response_bytes?;
        let header = self.header_bytes?;
        let overhead = charge.checked_sub(self.received_bytes)?;
        if !(header..=BUFFER).contains(&overhead) {
            return None;
        }
        let opening = self.received_bytes.checked_sub(self.timed_bytes)?;
        let framing = overhead - header;
        match self.framing.as_deref()? {
            "content_length"
                if header >= fixed_header && framing == 0 && opening <= BUFFER - header =>
            {
                Some(charge)
            }
            "chunked" => {
                let min_header = b"HTTP/1.1 200\r\nTransfer-Encoding:chunked\r\n\r\n".len() as u64;
                let line = if self.received_bytes == 0 {
                    0
                } else {
                    u64::from(self.received_bytes.ilog(16)) + 3
                };
                // A complete nonempty body also has a trailing CRLF and
                // at least one zero digit followed by two more CRLFs.
                let minimum = if self.truncated { line } else { line + 7 };
                let prefix = if opening > 0 {
                    u64::from(opening.ilog(16)) + 3
                } else {
                    0
                };
                (header >= min_header && framing >= minimum && opening + prefix <= BUFFER - header)
                    .then_some(charge)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    V3,
    V4,
}

impl Policy {
    fn paths(self) -> usize {
        match self {
            Self::V3 => 4,
            Self::V4 => 2,
        }
    }

    fn status_bytes(self) -> u64 {
        match self {
            Self::V3 => STATUS_BYTES,
            Self::V4 => STATUS_BYTES + 1,
        }
    }

    // One preparation, then every endpoint and five download streams
    // per repetition, including warm-ups.
    fn allowance(self, attempts: u64) -> (u64, u64) {
        let reserve = (1 + (5 + self.paths() as u64) * attempts) * BUFFER;
        let wanted = (CEILING.saturating_sub(reserve) / (5 * attempts)).clamp(1 << 20, 8 << 20);
        (reserve, wanted)
    }
}

const PACE_MS: u64 = 600;

fn minimum_header(wanted: u64) -> u64 {
    b"HTTP/1.1 200\r\nContent-Length:\r\n\r\n".len() as u64 + u64::from(wanted.ilog10() + 1)
}

/// Successful slots provide a lower bound. Even a failed request cannot
/// spend more than its body and one 64 KiB response allowance.
pub(super) fn matches_prefix(
    module: &ModuleResult,
    workload: super::Profile,
    samples: &[ModuleSampleEvent],
) -> bool {
    let policy = match module.module.version.as_str() {
        "3.0.0" => Policy::V3,
        "4.0.0" | "4.0.1" => Policy::V4,
        _ => return false,
    };
    let (warm, measured, _) = super::schedule(workload);
    let count = warm + measured;
    let (_, wanted) = policy.allowance(count as u64);
    let connected = super::stream::enough_successes(&samples[..count.min(samples.len())]);
    if samples.len() > count && !connected {
        return false;
    }
    // The preparation itself may have failed before reading any bytes.
    let mut minimum = if samples.is_empty() {
        0
    } else {
        policy.status_bytes()
    };
    for sample in samples {
        if sample.value == 0.0 {
            continue;
        }
        let streams = match sample.metric_key.as_str() {
            CONNECT => {
                if !fits(sample.value, sample.duration_ms)
                    || sample.value >= REQUEST_DEADLINE_NS as f64 / 1e6
                {
                    return false;
                }
                minimum += policy.status_bytes();
                continue;
            }
            "download.single" => 1,
            "download.multi" => 4,
            _ => return false,
        };
        // Every positive rate requires the complete body on each stream.
        // Only bytes coalesced in the opening read can be outside the
        // timed window. The full span must include at least five ms.
        let header = minimum_header(wanted);
        let timed_min = streams * (wanted + header - BUFFER).max(512 << 10);
        let bytes_per_ms = sample.value * 1000.0 / 8.0;
        if !fits(5.0, sample.duration_ms)
            || !fits(timed_min as f64, bytes_per_ms * sample.duration_ms)
            || !fits(bytes_per_ms * 5.0, (streams * wanted) as f64)
        {
            return false;
        }
        minimum += streams * (wanted + header);
    }
    if policy == Policy::V3 {
        return minimum <= CEILING;
    }
    let Some(partial) = module.context.get("transfer_partial") else {
        // A panic can drop local counters before returning to the runner.
        return samples.is_empty()
            || (module.status == darcbench_protocol::metrics::ModuleStatus::Failed
                && module.error.as_deref() == Some("The module worker did not complete."));
    };
    // Cancellation or refusal can occur after charging the next group
    // but before emitting its sample. No later group can have started.
    let next = samples.len() + 1;
    let mut maximum = (1 + policy.paths() * next.min(count)) as u64 * BUFFER;
    if connected {
        let singles = next.saturating_sub(count).min(count);
        let groups = next.saturating_sub(2 * count).min(count);
        maximum += (singles + 4 * groups) as u64 * (wanted + BUFFER);
    }
    if partial["refused_status"].is_u64() {
        minimum += policy.status_bytes();
    }
    partial["bytes_spent"]
        .as_u64()
        .is_some_and(|n| (minimum..=maximum.min(CEILING)).contains(&n))
}

pub(super) fn partial_consistent(module: &ModuleResult) -> bool {
    use darcbench_protocol::metrics::ModuleStatus;
    let partial = module.context.get("transfer_partial");
    if !matches!(
        module.status,
        ModuleStatus::Failed | ModuleStatus::Cancelled
    ) {
        return partial.is_none();
    }
    // The runner can stop before making a request or loading trust roots.
    if !module.metrics.is_empty() || module.context.contains_key("transfer") {
        return false;
    }
    let Some(record) = partial else {
        return true;
    };
    let Some(n) = record.get("bytes_spent").and_then(|v| v.as_u64()) else {
        return false;
    };
    let Some(status) = record.get("refused_status") else {
        return false;
    };
    n <= CEILING
        && record.get("ceiling_bytes").and_then(|v| v.as_u64()) == Some(CEILING)
        && (status.is_null()
            || (n > STATUS_BYTES
                && status
                    .as_u64()
                    .is_some_and(|code| (100..600).contains(&code) && code != 200)))
}

// The fixed order identifies the primary TLS and TTFB slot and the TCP
// series contributing to jitter. Reordering would relabel old timings.
fn check_paths(module: &ModuleResult, policy: Policy) -> Result<(), Issue> {
    let ctx = &module.context;
    let endpoints = match policy {
        Policy::V3 => serde_json::json!([
            {"host":"speed.cloudflare.com","operator":"Cloudflare","role":"Throughput"},
            {"host":"one.one.one.one","operator":"Cloudflare","role":"LatencyProbe"},
            {"host":"dns.google","operator":"Google Public DNS","role":"LatencyProbe"},
            {"host":"dns.quad9.net","operator":"Quad9","role":"LatencyProbe"}
        ]),
        Policy::V4 => serde_json::json!([
            {"host":"mysygnal.net","operator":"MySygnal","role":"Throughput"},
            {"host":"speeed.com.br","operator":"Speeed","role":"LatencyProbe"}
        ]),
    };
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
    let policy = match module.module.version.as_str() {
        "3.0.0" => Policy::V3,
        "4.0.0" | "4.0.1" => Policy::V4,
        _ => return Err((CONNECT, "module.version")),
    };
    check_paths(module, policy)?;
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
    let (reserve, wanted) = policy.allowance(n);
    if transfer.ceiling_bytes != CEILING
        || transfer.bytes_spent > CEILING
        || !(policy.status_bytes()..=BUFFER).contains(&transfer.preparation_bytes)
        || (policy == Policy::V4 && transfer.pace_ms_per_stream != Some(PACE_MS))
        || transfer.parallel_streams != 4
        || transfer.download_bytes_per_stream != wanted
        || transfer.response_overhead_reserve_bytes != reserve
    {
        return Err((CONNECT, TRANSFER));
    }
    let mut spent = transfer.preparation_bytes + verify_probes(module, &probes, policy)?;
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
            let rate = recompute_rate(&attempt, count, wanted, policy).ok_or((key, DOWNLOAD))?;
            if policy == Policy::V4 {
                elapsed_ms += (PACE_MS * count as u64) as f64;
            }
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
fn recompute_rate(attempt: &Attempt, count: usize, wanted: u64, policy: Policy) -> Option<f64> {
    if attempt.streams.len() != count {
        return None;
    }
    // Minimum header for the fixed-length representation. The chunked
    // representation has a separate minimum and framing overhead.
    let header = minimum_header(wanted);
    let mut timed = 0;
    let mut min_bytes = 0;
    let mut max_bytes = 0;
    let mut end = 0;
    let mut origin = u64::MAX;
    let mut common_start = 0;
    let mut common_end = u64::MAX;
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
            || (policy == Policy::V3 && s.received_bytes - s.timed_bytes > BUFFER - header)
            || duration >= REQUEST_DEADLINE_NS
            || s.truncated != (s.received_bytes < wanted)
        {
            return None;
        }
        valid &= !s.truncated && s.timed_bytes >= 512 * 1024 && duration >= 5_000_000;
        origin = origin.min(s.start_ns);
        end = end.max(s.end_ns);
        timed += s.timed_bytes;
        common_start = common_start.max(s.start_ns);
        common_end = common_end.min(s.end_ns);
        match policy {
            Policy::V3 => {
                min_bytes += s.received_bytes + header;
                max_bytes += s.timed_bytes + BUFFER;
            }
            Policy::V4 => {
                let response = s.checked_charge(header)?;
                min_bytes += response;
                max_bytes += response;
            }
        }
    }
    if policy == Policy::V4 {
        let overlap = attempt
            .streams
            .iter()
            .all(Option::is_some)
            .then_some(common_end.saturating_sub(common_start));
        if attempt.common_ns != overlap {
            return None;
        }
        valid &= overlap.is_some_and(|ns| ns >= 5_000_000);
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

fn verify_probes(module: &ModuleResult, probes: &[Probe], policy: Policy) -> Result<u64, Issue> {
    let mut spent = 0;
    let mut failed = 0;
    let warmups = probes.iter().take_while(|p| p.sample.warmup).count();
    let mut paths: Vec<Vec<f64>> = vec![Vec::new(); policy.paths()];
    let mut series: [Vec<MetricSample>; 4] = Default::default();
    for (index, probe) in probes.iter().enumerate() {
        let warmup = index < warmups;
        let rep = if warmup { index } else { index - warmups };
        if probe.sample.warmup != warmup
            || probe.sample.rep as usize != rep
            || probe.paths.len() != policy.paths()
            || probe.response_bytes > policy.paths() as u64 * BUFFER
            || probe.response_bytes
                < policy.status_bytes() * probe.paths.iter().flatten().count() as u64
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_downloads_keep_their_historical_rate_only_in_version_three() {
        for (last_ms, common_ms) in [(1500, 0), (496, 4), (495, 5), (200, 300)] {
            let mut attempt = Attempt {
                sample: MetricSample {
                    rep: 0,
                    value: 0.0,
                    duration_ms: 2010.0,
                    warmup: false,
                },
                response_bytes: 4 * (1_000_000 + 128),
                streams: [0, 100, 200, last_ms]
                    .into_iter()
                    .map(|t| {
                        Some(Stream {
                            timed_bytes: 1_000_000,
                            header_bytes: Some(128),
                            response_bytes: Some(1_000_128),
                            framing: Some("content_length".into()),
                            received_bytes: 1_000_000,
                            start_ns: t * 1_000_000,
                            end_ns: (t + 500) * 1_000_000,
                            truncated: false,
                            ipv6: false,
                        })
                    })
                    .collect(),
                common_ns: None,
            };
            let rate = recompute_rate(&attempt, 4, 1_000_000, Policy::V3);
            assert!(rate.is_some_and(|x| x > 0.0));
            let replay = |a: &Attempt| recompute_rate(a, 4, 1_000_000, Policy::V4);
            assert_eq!(replay(&attempt), None);
            attempt.common_ns = Some(common_ms * 1_000_000);
            assert_eq!(
                replay(&attempt),
                if common_ms < 5 { Some(0.0) } else { rate }
            );
            attempt.common_ns = Some(common_ms * 1_000_000 + 1);
            assert_eq!(replay(&attempt), None);
        }
    }
}
