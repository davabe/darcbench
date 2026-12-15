//! `network.transfer` - the Phase 2 network module.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `dns_resolve.mean` | ms | How long a name costs before any byte moves |
//! | `tcp_connect.mean` | ms | Round-trip time to the nearest major edge |
//! | `tcp_connect.jitter` | ms | How *steady* that round trip is |
//! | `tls_handshake.mean` | ms | The cost every HTTPS connection pays |
//! | `ttfb.mean` | ms | Request out, first byte back |
//! | `download.single` | Mbit/s | One stream, as a single client sees it |
//! | `download.multi` | Mbit/s | Four streams, as a busy server sees it |
//!
//! The four phases are timed **separately** and never rolled into one number,
//! because they fail for different reasons and have different fixes: slow DNS
//! is a resolver problem, slow connect is distance or routing, slow TLS is CPU
//! or a bad cipher choice, and slow TTFB after all three is the far end.
//!
//! # Why one stream and four are both reported
//!
//! A single TCP stream on a long fat path is limited by window size and loss
//! recovery, not by the link. A server serving many clients has many streams.
//! Reporting only one understates a good link; reporting only four hides a
//! machine that cannot fill a pipe with one connection. They are different
//! questions and get different metrics.
//!
//! # Safety: this module is why the endpoint table is a `const`
//!
//! `docs/THREAT-MODEL.md` (T-DDOS) is permanent and binding: *"A benchmark
//! suite that lets you point a load generator at an arbitrary URL is a DDoS
//! tool with a scoring model."* Every host contacted here comes from
//! [`crate::network_endpoints`], which is a compile-time table. No API field,
//! environment variable or configuration file reaches it. The only value this
//! module ever formats into a request is a byte count it computed and clamped
//! itself.
//!
//! The application charges all decrypted HTTP response reads, including
//! reachability, warm-ups and failed attempts, to [`TRANSFER_CEILING_BYTES`].
//! This is not a wire-byte counter. DNS, TLS, request bytes, transport overhead
//! and unread buffered bytes can also contribute to metered bandwidth.
//!
//! # What this module deliberately does not do
//!
//! **Packet loss.** Measuring it properly needs ICMP or raw sockets, which need
//! privileges this module does not take and `unsafe` this workspace forbids.
//! Inferring it from TCP behaviour would be a guess wearing a precise name, so
//! it is declared as not measured rather than estimated.
//!
//! **Upload.** Sending bulk data to a third party is a different traffic
//! profile and a different conversation with whoever runs the endpoint. Left
//! out until there is an endpoint whose published purpose covers it.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use darcbench_protocol::metrics::{Metric, MetricSample, Warning, WarningCode};
use darcbench_protocol::stats::{metric_outlier_indices, summarize};
use darcbench_protocol::{ModuleId, Profile};

use crate::harness::try_time_reps;
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPlan, RepetitionPolicy, SafetyClass,
};
use crate::network_endpoints::{
    Endpoint, LATENCY_ENDPOINTS, THROUGHPUT_ENDPOINT, TRANSFER_CEILING_BYTES,
};
use crate::request_io::{RequestDeadline, RequestSocket};

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "3.0.0";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "network.transfer";

use crate::registry::MetricSpec;
const DNS_MEAN: MetricSpec = MetricSpec::lower("dns_resolve.mean", "ms");
const TCP_MEAN: MetricSpec = MetricSpec::lower("tcp_connect.mean", "ms");
const TCP_JITTER: MetricSpec = MetricSpec::lower("tcp_connect.jitter", "ms");
const TLS_MEAN: MetricSpec = MetricSpec::lower("tls_handshake.mean", "ms");
const TTFB_MEAN: MetricSpec = MetricSpec::lower("ttfb.mean", "ms");
const DOWNLOADS: [(MetricSpec, &str, usize); 2] = [
    (
        MetricSpec::higher("download.single", "Mbit/s"),
        "Download (1 stream)",
        1,
    ),
    (
        MetricSpec::higher("download.multi", "Mbit/s"),
        "Download (4 streams)",
        PARALLEL_STREAMS,
    ),
];

#[cfg(test)]
pub(crate) fn metric_specs() -> Vec<MetricSpec> {
    [DNS_MEAN, TCP_MEAN, TCP_JITTER, TLS_MEAN, TTFB_MEAN]
        .into_iter()
        .chain(DOWNLOADS.map(|shape| shape.0))
        .collect()
}

/// Maximum TCP connect time or wait for one socket read or write.
const TIMEOUT: Duration = Duration::from_secs(10);

/// From the start of system DNS through the final response byte. Allow a
/// slower sustained transfer than the 20 Mbit/s estimate, but never renew
/// this deadline when the peer makes progress.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Poll cancellation while waiting on an established socket. Short polls
/// retry the same I/O without reconnecting or repeating the HTTP request.
const CANCEL_POLL: Duration = Duration::from_millis(250);

/// Streams opened by the multi-stream download.
///
/// Four rather than a larger number: it is enough to show whether a machine can
/// use more of its link with concurrency, and few enough that the module is not
/// opening a connection storm at a third party.
const PARALLEL_STREAMS: usize = 4;

/// Largest download this module will request from one stream.
const MAX_DOWNLOAD_BYTES: u64 = 8 << 20;

/// The metrics that describe the *path* to a third party rather than this
/// machine, and are therefore neither scored nor allowed to degrade a run.
///
/// A machine whose link renegotiated from 1000 to 100 Mbit/s moved every
/// throughput metric here by four to five times and moved not one of these:
/// `tcp_connect.mean` 24.3 ms to 24.3 ms, `ttfb.mean` 61.4 to 59.5. They cannot
/// be describing this machine's networking. Across hosts they track distance to
/// the endpoint - 2.09, 4.92 and 24.32 ms, the last two on identical 1 Gbit
/// links. `docs/FIELD-EVIDENCE.md` has the experiment.
///
/// So they are measured, published, and excluded from both the score - by
/// having no anchor, which puts them in `unreferenced_metrics` - and from the
/// stability judgement here. Degrading a run because somebody else's CDN was
/// slow makes the machine unrankable for a fact about the machine's postcode.
///
/// A list of keys rather than a property on the metric, because this module
/// owns every one of them and knows exactly which of its own measurements point
/// outwards. The objection to a list is that it lives somewhere that does not
/// know what it names; this one is twenty lines from where they are built.
///
/// `tcp_connect.jitter` was already here alone, for a narrower reason that is
/// still true: it summarises one value per path, so its spread is endpoint
/// diversity rather than instability.
const PATH_LATENCY_METRICS: &[&str] = &[
    "dns_resolve.mean",
    "tcp_connect.mean",
    "tcp_connect.jitter",
    "tls_handshake.mean",
    "ttfb.mean",
];

/// Smallest download still worth timing.
const MIN_DOWNLOAD_BYTES: u64 = 1 << 20;

/// Bytes requested per download repetition, per stream.
///
/// Deliberately **not** calibrated to `target_rep_ms`. Calibration would let a
/// fast link pull progressively more from a third-party service to fill a time
/// budget, which is exactly the amplifier shape the methodology forbids: a
/// faster machine would take more from the endpoint, not finish sooner.
///
/// Instead the size is derived from the transfer ceiling and the repetition
/// count, so the *whole run* fits inside the ceiling whatever profile selected
/// it. Without this a `deep` run wants 560 MiB and an `endurance` run 1.3 GiB
/// against a 512 MiB ceiling, and the module would spend the second half of
/// every long run tripping its own emergency brake.
fn download_bytes(params: &ModuleParams) -> u64 {
    let reps = (u64::from(params.warmup_reps) + u64::from(params.measured_reps)).max(1);
    // Both download shapes run every repetition: one stream, then four.
    let transfers = reps.saturating_mul(1 + PARALLEL_STREAMS as u64);
    let payload_budget = TRANSFER_CEILING_BYTES.saturating_sub(response_overhead_reserve(params));
    (payload_budget / transfers.max(1)).clamp(MIN_DOWNLOAD_BYTES, MAX_DOWNLOAD_BYTES)
}

/// Worst-case response bytes outside the requested download payloads.
///
/// Every connection's opening read can contain up to one full read buffer of
/// HTTP headers or probe response. Reserving it up front prevents payload
/// sizing from consuming the entire ceiling and starving later probes or the
/// final multi-stream repetition.
fn response_overhead_reserve(params: &ModuleParams) -> u64 {
    let reps = (u64::from(params.warmup_reps) + u64::from(params.measured_reps)).max(1);
    let latency_connections = reps.saturating_mul(1 + LATENCY_ENDPOINTS.len() as u64);
    let download_connections = reps.saturating_mul(1 + PARALLEL_STREAMS as u64);
    let reachability_connection = 1_u64;
    reachability_connection
        .saturating_add(latency_connections)
        .saturating_add(download_connections)
        .saturating_mul(READ_CHUNK as u64)
}

/// Bytes read from a latency probe before the connection is dropped.
///
/// Enough to have seen the first byte of the response; the body is not wanted.
const PROBE_READ_BYTES: usize = 1;

/// Read buffer for draining a download.
const READ_CHUNK: usize = 64 * 1024;

/// Smallest transfer that may be turned into a rate.
const MIN_RATE_BYTES: u64 = 512 * 1024;

/// Shortest transfer that may be turned into a rate. Below this the clock is
/// measuring itself rather than the link.
const MIN_RATE_SECONDS: f64 = 0.005;

/// Fewest successful samples before a metric is reported at all.
const MIN_SAMPLES: usize = 3;

// ---------------------------------------------------------------------------
// Transfer budget
// ---------------------------------------------------------------------------

/// The run's remaining transfer allowance.
///
/// Shared across threads because the multi-stream download spends from it
/// concurrently. Every read checks in before it happens, so the ceiling holds
/// even when four streams are draining at once.
#[derive(Debug)]
struct Budget {
    spent: AtomicU64,
    ceiling: u64,
}

impl Budget {
    fn new(ceiling: u64) -> Self {
        Self {
            spent: AtomicU64::new(0),
            ceiling,
        }
    }

    /// Reserves `bytes`, returning how many were actually available.
    ///
    /// A compare-and-swap loop rather than a plain `fetch_add`, so a concurrent
    /// reservation can never push the total past the ceiling even briefly.
    fn reserve(&self, bytes: u64) -> u64 {
        let mut current = self.spent.load(Ordering::Relaxed);
        loop {
            let remaining = self.ceiling.saturating_sub(current);
            let granted = bytes.min(remaining);
            if granted == 0 {
                return 0;
            }
            match self.spent.compare_exchange_weak(
                current,
                current + granted,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return granted,
                Err(observed) => current = observed,
            }
        }
    }

    /// Returns an unused part of a reservation.
    ///
    /// Return any unused part of the buffer reservation. Only bytes delivered
    /// to the application count against this budget.
    fn refund(&self, bytes: u64) {
        if bytes > 0 {
            self.spent.fetch_sub(bytes, Ordering::Relaxed);
        }
    }

    fn spent(&self) -> u64 {
        self.spent.load(Ordering::Relaxed)
    }

    fn exhausted(&self) -> bool {
        self.spent() >= self.ceiling
    }
}

// ---------------------------------------------------------------------------
// One timed connection
// ---------------------------------------------------------------------------

fn transfer_deadline<'a>(
    reporter: &'a dyn ModuleReporter,
    now: &'a dyn Fn() -> Instant,
) -> RequestDeadline<'a> {
    RequestDeadline::new(reporter, now, now() + REQUEST_TIMEOUT, TIMEOUT, CANCEL_POLL)
}
/// Timings for one connection, in milliseconds. Every phase is separate.
#[derive(Clone, Copy, Debug, Default)]
struct Phases {
    dns_ms: f64,
    connect_ms: f64,
    tls_ms: f64,
    ttfb_ms: f64,
    /// Body bytes read inside the timed window. Bytes coalesced into the
    /// opening header read are deliberately excluded because they arrived
    /// before this window began.
    body_bytes: u64,
    /// Include any response body bytes in the opening read for completeness.
    received_bytes: u64,
    /// Timed body interval on the process-wide monotonic clock. Four streams
    /// can start and finish at different times even within one repetition.
    body_window: Option<(Instant, Instant)>,
    /// An address record is not proof of IPv6 connectivity.
    resolved_ipv6: bool,
    /// Which address family the connection actually used.
    ipv6: bool,
    /// True when the requested response body was incomplete for any reason.
    truncated: bool,
}

/// All requested streams must complete. Rate is timed payload divided by the
/// union's wall-clock span, including any gaps between transfers. Adding rates
/// would count non-overlapping work as simultaneous throughput.
fn download_rate(streams: &[Option<Phases>]) -> Option<f64> {
    let mut bytes = 0_u64;
    let (mut start, mut finish) = streams.first()?.as_ref()?.body_window?;
    for stream in streams {
        let phases = stream.as_ref()?;
        let (first, last) = phases.body_window?;
        if phases.truncated
            || phases.body_bytes < MIN_RATE_BYTES
            || last.duration_since(first).as_secs_f64() < MIN_RATE_SECONDS
        {
            return None;
        }
        start = start.min(first);
        finish = finish.max(last);
        bytes = bytes.checked_add(phases.body_bytes)?;
    }
    Some(bytes as f64 * 8.0 / finish.duration_since(start).as_secs_f64() / 1_000_000.0)
}

/// A TLS client configuration built once and shared by every connection.
///
/// Trust anchors come from the host store - see ADR-0011: a tool running on
/// someone else's server should trust the CAs that machine's administrator
/// trusts, not a snapshot baked into the binary.
fn tls_config() -> Result<Arc<rustls::ClientConfig>, ModuleError> {
    let mut roots = rustls::RootCertStore::empty();
    let loaded = rustls_native_certs::load_native_certs();
    for certificate in loaded.certs {
        // A store can legitimately contain a certificate rustls will not parse;
        // that is not a reason to refuse to run.
        let _ = roots.add(certificate);
    }
    if roots.is_empty() {
        return Err(ModuleError::Precondition(
            "this host has no usable TLS trust anchors, so no measurement can be authenticated; \
             refusing rather than trusting roots the administrator did not configure"
                .into(),
        ));
    }
    let mut config = rustls::ClientConfig::builder_with_provider(crate::tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| ModuleError::Precondition(format!("TLS configuration failed: {error}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Every handshake must be a full one. With resumption on, the first
    // connection pays 130 ms and every later one resumes in under a
    // millisecond, so the reported "TLS handshake" would be an average of two
    // different operations and would flatter the machine. A fresh visitor to a
    // server pays the full handshake, and that is the cost worth reporting.
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

/// Resolves, connects, handshakes and optionally downloads, timing each phase.
///
/// `download_bytes` of `None` means a latency probe: the response is opened and
/// the first byte read, then the connection is dropped.
fn measure(
    endpoint: &Endpoint,
    config: &Arc<rustls::ClientConfig>,
    download_bytes: Option<u64>,
    budget: &Budget,
    prefer_ipv6: bool,
    deadline: RequestDeadline<'_>,
) -> std::io::Result<Phases> {
    let mut phases = Phases::default();

    // --- DNS -------------------------------------------------------------
    let (addresses, dns_ms) = deadline.blocking_phase(|_| {
        (endpoint.host, endpoint.port)
            .to_socket_addrs()
            .map(|addresses| addresses.collect::<Vec<_>>())
    })?;
    phases.dns_ms = dns_ms;
    let address = pick_address(&addresses, prefer_ipv6).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} resolved to no usable address", endpoint.host),
        )
    })?;
    phases.resolved_ipv6 = addresses.iter().any(SocketAddr::is_ipv6);
    phases.ipv6 = address.is_ipv6();

    // --- TCP -------------------------------------------------------------
    let (tcp, connect_ms) =
        deadline.blocking_phase(|left| TcpStream::connect_timeout(&address, TIMEOUT.min(left)))?;
    phases.connect_ms = connect_ms;
    // Nagle would batch the request write and distort TTFB.
    tcp.set_nodelay(true)?;
    let mut stream = RequestSocket::new(tcp, deadline);
    // --- TLS -------------------------------------------------------------
    let server_name = rustls_pki_types::ServerName::try_from(endpoint.host)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
        .to_owned();
    let mut connection = rustls::ClientConnection::new(config.clone(), server_name)
        .map_err(std::io::Error::other)?;
    let started = Instant::now();
    // Drive the handshake to completion before timing anything else, so the
    // TLS number is the handshake and not the handshake plus the request.
    while connection.is_handshaking() {
        deadline.remaining()?;
        if connection.wants_write() {
            if connection.write_tls(&mut stream)? == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
        } else if connection.wants_read() {
            if connection.read_tls(&mut stream)? == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed during the TLS handshake",
                ));
            }
            connection
                .process_new_packets()
                .map_err(std::io::Error::other)?;
        } else {
            return Err(io::Error::other("TLS handshake made no progress"));
        }
    }
    phases.tls_ms = started.elapsed().as_secs_f64() * 1000.0;

    // --- request ---------------------------------------------------------
    deadline.remaining()?;
    let path = match download_bytes {
        Some(bytes) => endpoint.download_path(bytes),
        None => endpoint.probe_path(),
    };
    // The request line is assembled from compile-time constants plus a byte
    // count this module computed. Nothing here comes from a caller.
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: darcbench/{VERSION}\r\n\
         Accept: */*\r\nConnection: close\r\n\r\n",
        endpoint.host
    );

    let mut tls = rustls::Stream::new(&mut connection, &mut stream);
    let started = Instant::now();
    tls.write_all(request.as_bytes())?;
    deadline.remaining()?;
    tls.flush()?;

    // --- response --------------------------------------------------------
    //
    // The first read is charged to the budget like every other. It is the only
    // read a latency probe performs, and there are more probe connections in a
    // run than download connections, so leaving it uncharged meant real traffic
    // exceeded the ceiling by every probe's response - a ceiling described as
    // enforced rather than documented cannot be approximately right.
    deadline.remaining()?;
    let mut buffer = vec![0u8; READ_CHUNK];
    let granted = budget.reserve(READ_CHUNK as u64);
    if granted == 0 {
        // An error rather than a truncated `Phases`: with no response read at
        // all there are no phase timings to report, and the run-level ceiling
        // warning already says what happened.
        return Err(std::io::Error::other(
            "transfer ceiling reached before the response could be read",
        ));
    }
    let read = match tls.read(&mut buffer[..granted as usize]) {
        Ok(n) => {
            budget.refund(granted - n as u64);
            n
        }
        Err(error) => {
            budget.refund(granted);
            return Err(error);
        }
    };
    phases.ttfb_ms = started.elapsed().as_secs_f64() * 1000.0;
    deadline.remaining()?;
    if read == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "no response",
        ));
    }

    let Some(wanted) = download_bytes else {
        debug_assert!(read >= PROBE_READ_BYTES);
        http_status(&buffer[..read]).ok_or_else(|| {
            std::io::Error::other("response did not begin with an HTTP/1.x status line")
        })?;
        return Ok(phases);
    };
    finish_download(
        &mut tls,
        budget,
        &mut buffer,
        read,
        wanted,
        phases,
        deadline,
    )
}

/// Keep the framing and body reader independent of TLS so tests can exercise
/// opening reads, premature EOF and the budget with in-memory responses.
fn finish_download(
    tls: &mut impl Read,
    budget: &Budget,
    buffer: &mut [u8],
    read: usize,
    wanted: u64,
    mut phases: Phases,
    deadline: RequestDeadline<'_>,
) -> std::io::Result<Phases> {
    let body_offset = download_body_offset(&buffer[..read], wanted).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "expected HTTP 200 with one matching Content-Length and an unencoded body",
        )
    })?;

    // Body timing starts after the opening response read, so it measures the
    // sustained transfer rather than transfer plus the far end's think time -
    // that is what `ttfb` is for. Body bytes coalesced into that opening read
    // are excluded from the rate below because their arrival was not timed.
    let mut received = (read - body_offset) as u64;
    // The opening read completed before this instant. Crediting its body bytes
    // to a timer that did not observe them inflated short and fast transfers.
    // Keep them for completeness accounting, but not for the rate numerator.
    let body_started = Instant::now();
    let mut timed = 0_u64;
    while received < wanted {
        // rustls can supply buffered bytes without touching the socket.
        deadline.remaining()?;
        // Do not temporarily claim bytes needed by another stream when
        // this body needs less than one final read buffer.
        let remaining = wanted - received;
        let granted = budget.reserve(remaining.min(READ_CHUNK as u64));
        if granted == 0 {
            break;
        }
        match tls.read(&mut buffer[..granted as usize]) {
            Ok(0) => {
                budget.refund(granted);
                break;
            }
            Ok(n) => {
                budget.refund(granted - n as u64);
                received += n as u64;
                timed += n as u64;
            }
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                budget.refund(granted);
                break;
            }
            Err(error) => {
                budget.refund(granted);
                return Err(error);
            }
        }
    }
    phases.body_window = Some((body_started, Instant::now()));
    // Charge every byte delivered, including a final read that arrived late.
    deadline.remaining()?;
    phases.body_bytes = timed;
    phases.received_bytes = received;
    phases.truncated = body_is_incomplete(received, wanted);
    Ok(phases)
}

fn body_is_incomplete(received: u64, wanted: u64) -> bool {
    received < wanted
}

/// Only fixed-length identity responses are in scope. Counting chunk headers
/// or compression bytes as payload can turn a short body into a valid rate.
fn download_body_offset(head: &[u8], wanted: u64) -> Option<usize> {
    if http_status(head)? != 200 {
        return None;
    }
    let offset = header_end(head)?;
    let headers = std::str::from_utf8(&head[..offset])
        .ok()?
        .strip_suffix("\r\n\r\n")?;
    let mut fields = headers.split("\r\n");
    if fields.next()?.contains(['\r', '\n']) {
        return None;
    }
    let mut length = None;
    for header in fields {
        let (key, value) = header.split_once(':')?;
        if key.is_empty()
            || key.bytes().any(|b| !b.is_ascii_graphic())
            || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
        {
            return None;
        }
        let value = value.trim_matches([' ', '\t']);
        if key.eq_ignore_ascii_case("content-length") {
            if length.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            length = Some(value.parse::<u64>().ok()?);
        } else if key.eq_ignore_ascii_case("transfer-encoding")
            || (key.eq_ignore_ascii_case("content-encoding")
                && !value.eq_ignore_ascii_case("identity"))
        {
            return None;
        }
    }
    (length == Some(wanted) && (head.len() - offset) as u64 <= wanted).then_some(offset)
}

/// A complete status line is required even for a timing-only probe.
fn http_status(response: &[u8]) -> Option<u16> {
    let line_end = response.iter().position(|b| *b == b'\n')?;
    let line = std::str::from_utf8(&response[..line_end])
        .ok()?
        .trim_end_matches('\r');
    let mut parts = line.split(' ');
    if !matches!(parts.next()?, "HTTP/1.0" | "HTTP/1.1") {
        return None;
    }
    let code = parts.next()?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let status = code.parse().ok()?;
    (100..600).contains(&status).then_some(status)
}

/// Offset of the first body byte: just past the blank line ending the headers.
///
/// Returns `None` when the headers did not fit in what was read. That is
/// treated as an error rather than guessed at, because guessing the boundary
/// wrong silently mis-attributes header bytes to the payload - which is the
/// defect this function exists to close.
fn header_end(response: &[u8]) -> Option<usize> {
    response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
        // Tolerated because a bare-LF response is legal enough to read and a
        // measurement endpoint that sends one is not worth failing over.
        .or_else(|| {
            response
                .windows(2)
                .position(|w| w == b"\n\n")
                .map(|at| at + 2)
        })
}

/// Chooses an address, honouring the requested family when it is available.
fn pick_address(addresses: &[SocketAddr], prefer_ipv6: bool) -> Option<SocketAddr> {
    addresses
        .iter()
        .find(|a| a.is_ipv6() == prefer_ipv6)
        .or_else(|| addresses.first())
        .copied()
}

/// Private injection point for deterministic offline tests. The production
/// caller always uses the compiled endpoints, trust policy and shared budget.
type Request<'a> = dyn Fn(&Endpoint, Option<u64>, &Budget) -> std::io::Result<Phases> + Sync + 'a;

// ---------------------------------------------------------------------------
// The module
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct NetworkTransfer {
    manifest: ModuleManifest,
}

impl Default for NetworkTransfer {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkTransfer {
    pub fn new() -> Self {
        // Justified `expect`: `MODULE_ID` is a compile-time constant whose
        // validity under the ModuleId grammar is asserted by a unit test in
        // this file. There is no runtime input here to fail on.
        #[allow(clippy::expect_used)]
        let id = ModuleId::new(MODULE_ID).expect("MODULE_ID is a valid module id");
        Self {
            manifest: ModuleManifest {
                id,
                version: VERSION.to_string(),
                title: "Network transfer and latency".to_string(),
                purpose: "Measure DNS resolution, TCP connect, connect jitter, TLS handshake, \
                          time to first byte and single- and multi-stream download throughput \
                          against a compile-time allow-list of public measurement endpoints."
                    .to_string(),
                repetition_policy: RepetitionPolicy::Profiled,
                safety_class: SafetyClass::UsesNetwork,
                dependencies: vec![],
                max_bytes_written: 0,
                max_network_bytes: TRANSFER_CEILING_BYTES,
                cleanup: "None required: connections are closed when each measurement returns, \
                          and nothing is written to disk or left at any remote endpoint."
                    .to_string(),
                validation: vec![
                    "Each timed metric requires at least three successful measured \
                     repetitions. Zero marks an unusable attempt and warm-ups are excluded. \
                     Jitter uses one sample standard deviation per path with at least three \
                     measured connect times."
                        .to_string(),
                    "The application reserves its HTTP response allowance before each read. \
                     A measurement curtailed by the ceiling degrades the result."
                        .to_string(),
                    "A failed reachability probe to the throughput endpoint stops the \
                     module."
                        .to_string(),
                    "Each request has a 60 s deadline from the start of system DNS through \
                     the last response read. TCP connect and each socket operation can wait \
                     up to 10 s. Progress never extends the request deadline."
                        .to_string(),
                    "Each stream needs at least 512 KiB of timed response data and at least \
                     5 ms of body time."
                        .to_string(),
                    "A download requires HTTP 200, one matching Content-Length and complete \
                     headers in the opening read. Chunked, encoded and ambiguous responses \
                     are rejected."
                        .to_string(),
                    "Throughput excludes headers and any body bytes in the opening read. \
                     Those body bytes count towards completeness and the transfer \
                     ceiling."
                        .to_string(),
                    "Every requested stream must finish. Any unusable measured download \
                     attempt degrades the result, even when enough other attempts \
                     succeed."
                        .to_string(),
                    "Throughput spread above the 0.30 stability bound raises a high-variance \
                     warning when the robust spread also indicates instability. The five \
                     path latencies are diagnostic."
                        .to_string(),
                ],
                limitations: vec![
                    "Throughput is measured against one provider's anycast network. It \
                     describes how well this machine reaches a nearby major edge, which is a \
                     reasonable proxy for serving the internet and is NOT universal network \
                     capacity. A different provider, a different continent or a congested \
                     peer would give a different number."
                        .to_string(),
                    "Packet loss is not measured. Doing it properly needs ICMP or raw \
                     sockets, which need privileges this module does not take; inferring it \
                     from TCP behaviour would be a guess wearing a precise name."
                        .to_string(),
                    "Upload is not measured. Sending bulk data to a third party is a \
                     different traffic profile and needs an endpoint whose published purpose \
                     covers it."
                        .to_string(),
                    "Application-layer HTTPS throughput is not the same measurement as raw \
                     link capacity, loopback throughput or provider routing quality, and the \
                     four are never conflated here."
                        .to_string(),
                    "A host that reaches the internet only through an HTTP proxy will \
                     report the endpoints as unreachable: the module connects directly, \
                     because a proxy in the path would be measuring the proxy."
                        .to_string(),
                    "Download size is fixed rather than calibrated to the repetition \
                     target, so on a very fast link a repetition finishes well under it. \
                     That is deliberate: calibrating would mean a faster machine pulling \
                     more data from a third party."
                        .to_string(),
                    "The ceiling counts decrypted HTTP response bytes read by the \
                     application. DNS, requests, TLS, transport overhead and unread buffered \
                     data can add to metered traffic."
                        .to_string(),
                    "Download rates describe successful attempts only. A slow or \
                     interrupted link can lose observations to timeouts. Inspect download_attempts \
                     before interpreting the surviving rates."
                        .to_string(),
                    "A blocking system DNS lookup can outlast the deadline and delay \
                     cancellation. The module discards late answers. Cancellation during \
                     TCP connect can take up to 10 s. Established sockets check for \
                     cancellation at intervals of up to 250 ms while waiting for I/O."
                        .to_string(),
                    "The IPv6 availability field records whether the throughput hostname \
                     resolved to an IPv6 address. It does not establish IPv6 connectivity."
                        .to_string(),
                ],
                comparability: vec![
                    "module.version".to_string(),
                    "agent.build_target".to_string(),
                    "endpoints".to_string(),
                    "ipv6_available".to_string(),
                ],
                // The internet is the noisiest thing DARCBench measures.
                // `docs/BENCHMARK-METHODOLOGY.md` targets < 0.15 for a good run
                // and 0.30 as the acceptable ceiling.
                stability_cv_bound: 0.30,
            },
        }
    }
}

impl BenchmarkModule for NetworkTransfer {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    fn repetition_plan(&self, profile: Profile) -> Option<RepetitionPlan> {
        let mut plan = RepetitionPlan::for_profile(profile, self.manifest.repetition_policy)?;
        plan.target_rep_ms = None;
        Some(plan)
    }

    fn estimated_duration_s(&self, params: &ModuleParams) -> u64 {
        let reps = u64::from(params.warmup_reps) + u64::from(params.measured_reps);
        // Allow 250 ms per serial probe and share an assumed 20 Mbit/s
        // across the parallel streams. Round only after summing the full
        // payload. Connection setup and congestion can still add time.
        let latency_s = (reps * (LATENCY_ENDPOINTS.len() as u64 + 1)).div_ceil(4);
        let bytes = download_bytes(params) * reps * (1 + PARALLEL_STREAMS as u64);
        latency_s + (bytes * 8).div_ceil(20_000_000)
    }

    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let config = tls_config()?;
        self.run_with(params, reporter, &|endpoint, bytes, budget| {
            let deadline = transfer_deadline(reporter, &Instant::now);
            measure(endpoint, &config, bytes, budget, false, deadline)
        })
    }
}

impl NetworkTransfer {
    fn run_with(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
        request: &Request<'_>,
    ) -> Result<ModuleOutput, ModuleError> {
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let budget = Budget::new(TRANSFER_CEILING_BYTES);

        let mut metrics = Vec::new();
        let mut warnings = Vec::new();

        // Reachability is established once, before anything is measured, so an
        // offline host fails immediately with a clear reason instead of
        // producing a run full of zeroes.
        let reachable = request(&THROUGHPUT_ENDPOINT, None, &budget);
        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let reachable = reachable.map_err(|error| {
            ModuleError::Precondition(format!(
                "the throughput endpoint {} was not reachable: {error}",
                THROUGHPUT_ENDPOINT.host
            ))
        })?;

        // --- latency shapes ------------------------------------------------
        //
        // One repetition samples every latency endpoint plus the throughput
        // host, so each repetition's value is the median across operators
        // rather than one provider's edge.
        let total_units = 3.0;
        let mut completed_units = 0.0f64;

        // Every metric is **one value per repetition**, like every other module
        // in the suite. Pooling each endpoint's raw samples into one series
        // instead would give `dns_resolve` a coefficient of variation above 100%
        // - not because resolution is unstable, but because four different names
        // legitimately cost different amounts - and the validator would flag
        // every network run as excessively variable.
        let preparation_bytes = budget.spent();
        let endpoints = crate::network_endpoints::all();
        let mut probes = Vec::new();
        let latency = try_time_reps(
            params,
            reporter,
            TCP_MEAN.key,
            TCP_MEAN.unit,
            completed_units,
            total_units,
            |_| {
                let before = budget.spent();
                let started = Instant::now();
                let answers: Vec<_> = endpoints
                    .iter()
                    .map(|endpoint| {
                        if budget.exhausted() || reporter.is_cancelled() {
                            None
                        } else {
                            request(endpoint, None, &budget).ok()
                        }
                    })
                    .collect();
                if reporter.is_cancelled() {
                    return Err(ModuleError::Cancelled);
                }
                let value = phase_median(&answers, |p| p.connect_ms);
                probes.push((answers, budget.spent() - before));
                Ok((value, started.elapsed().as_secs_f64() * 1000.0))
            },
        )?;
        warnings.extend(latency.warnings);
        completed_units += 1.0;

        // Copy the harness's phase-local index, warm-up flag and duration.
        // Missing phases stay in place as zeroes. An absent primary endpoint
        // must not shift TLS or TTFB forward by one repetition.
        let mut dns = Vec::new();
        let mut tls = Vec::new();
        let mut ttfb = Vec::new();
        let mut per_endpoint = vec![Vec::new(); endpoints.len()];
        let mut latency_attempts = Vec::new();
        let mut failures = 0;
        for (sample, (answers, response_bytes)) in latency.samples.iter().zip(&probes) {
            let phase = |value| MetricSample {
                value,
                ..sample.clone()
            };
            dns.push(phase(phase_median(answers, |p| p.dns_ms)));
            tls.push(phase(answers[0].map_or(0.0, |p| p.tls_ms)));
            ttfb.push(phase(answers[0].map_or(0.0, |p| p.ttfb_ms)));
            for (path, answer) in per_endpoint.iter_mut().zip(answers) {
                if let Some(p) = answer {
                    if !sample.warmup && p.connect_ms > 0.0 {
                        path.push(p.connect_ms);
                    }
                } else {
                    failures += 1;
                }
            }
            // The endpoint order matches context.endpoints. Keep the path
            // observations needed to reconstruct jitter, including failures.
            latency_attempts.push(serde_json::json!({
                "sample": sample,
                "response_bytes": response_bytes,
                "paths": answers.iter().map(|answer| answer.map(|p| serde_json::json!({
                    "dns_ms": p.dns_ms,
                    "connect_ms": p.connect_ms,
                    "tls_ms": p.tls_ms,
                    "ttfb_ms": p.ttfb_ms,
                    "ipv6": p.ipv6
                }))).collect::<Vec<_>>()
            }));
        }

        for (spec, label, samples) in [
            (DNS_MEAN, "DNS resolution", dns),
            (TCP_MEAN, "TCP connect", latency.samples),
            (TLS_MEAN, "TLS handshake", tls),
            (TTFB_MEAN, "Time to first byte", ttfb),
        ] {
            let key = spec.key;
            let Some(summary) = measured_summary(&samples) else {
                if key == TCP_MEAN.key {
                    return Err(ModuleError::NoSamples(key.into()));
                }
                warnings.push(Warning {
                    code: WarningCode::Informational,
                    message: format!("Fewer than {MIN_SAMPLES} successful measurements of `{key}`. See latency_attempts."),
                    metric_key: Some(key.into()),
                });
                continue;
            };
            metrics.push(Metric {
                key: key.into(),
                label: label.into(),
                unit: spec.unit.into(),
                direction: spec.direction,
                value: summary.median,
                outliers: metric_outlier_indices(&samples, 3.5),
                summary,
                samples,
                measures_dispersion: false,
                tail_quantile: false,
            });
        }
        if let Some(jitter) = path_jitter(&per_endpoint) {
            metrics.push(Metric {
                key: TCP_JITTER.key.into(),
                label: "TCP connect jitter (derived per path)".into(),
                unit: TCP_JITTER.unit.into(),
                direction: TCP_JITTER.direction,
                value: jitter.median,
                outliers: Vec::new(),
                measures_dispersion: true,
                tail_quantile: false,
                summary: jitter,
                samples: Vec::new(),
            });
        }
        if failures > 0 {
            warnings.push(Warning {
                code: WarningCode::Informational,
                message: format!(
                    "{failures} probes failed, including warm-ups. DNS and TCP use responding endpoints. TLS and TTFB use only the throughput endpoint."
                ),
                metric_key: None,
            });
        }

        // --- download shapes ------------------------------------------------
        // Whether the ceiling actually stopped work, as distinct from the
        // ceiling being reached. See where this is read, below.
        let mut curtailed = false;
        let mut download_attempts = serde_json::Map::new();
        let per_stream = download_bytes(params);
        for (spec, label, streams) in DOWNLOADS {
            let key = spec.key;
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            if budget.exhausted() {
                curtailed = true;
                warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "`{key}` was not measured: the run reached its {} MiB transfer ceiling. \
                         A benchmark suite must not become a traffic amplifier, so the ceiling \
                         wins over completeness.",
                        TRANSFER_CEILING_BYTES >> 20
                    ),
                    metric_key: Some(key.to_string()),
                });
                continue;
            }

            let mut attempts = Vec::new();
            let invalid_responses = AtomicU64::new(0);
            let outcome = try_time_reps(
                params,
                reporter,
                key,
                spec.unit,
                completed_units,
                total_units,
                |_| {
                    let before = budget.spent();
                    let started = Instant::now();
                    let group =
                        download(request, &budget, streams, per_stream, &invalid_responses)?;
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    if reporter.is_cancelled() {
                        return Err(ModuleError::Cancelled);
                    }
                    let rate = download_rate(&group).unwrap_or(0.0);
                    attempts.push((group, budget.spent() - before));
                    Ok((rate, elapsed))
                },
            )?;
            warnings.extend(outcome.warnings);
            completed_units += 1.0;
            let invalid = invalid_responses.into_inner();
            if invalid > 0 {
                warnings.push(Warning {
                    code: WarningCode::Informational,
                    message: format!(
                        "{invalid} HTTP responses for `{key}` were invalid or unsupported, including warm-ups. Expected 200 with one matching Content-Length. Encoded, chunked or ambiguous bodies are excluded."
                    ),
                    metric_key: Some(key.into()),
                });
            }
            // Withholding an under-sampled metric must not erase its failures.
            let records: Vec<_> = outcome
                .samples
                .iter()
                .zip(&attempts)
                .map(|(sample, (group, bytes))| download_record(sample, group, *bytes))
                .collect();
            download_attempts.insert(key.into(), serde_json::Value::Array(records));
            let failed = outcome
                .samples
                .iter()
                .filter(|s| !s.warmup && s.value == 0.0)
                .count();
            if failed > 0 {
                // Surviving rates can overstate a slow or intermittent link.
                // Degrade even when enough other repetitions yielded a rate.
                let warning = Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "`{key}` had {failed} unusable measured attempts. Each requires {streams} complete, timed streams. Rates reflect successful attempts only."
                    ),
                    metric_key: Some(key.into()),
                };
                reporter.warn(warning.clone());
                warnings.push(warning);
            }
            let Some(summary) = measured_summary(&outcome.samples) else {
                warnings.push(Warning {
                    code: WarningCode::ValidationFailed,
                    message: format!(
                        "`{key}` produced only {} usable sample(s); withheld rather than reported from noise.",
                        outcome.measured.len() - failed
                    ),
                    metric_key: Some(key.to_string()),
                });
                continue;
            };
            metrics.push(Metric {
                key: key.to_string(),
                label: label.to_string(),
                unit: spec.unit.to_string(),
                direction: spec.direction,
                value: summary.median,
                outliers: metric_outlier_indices(&outcome.samples, 3.5),
                summary,
                samples: outcome.samples,
                measures_dispersion: false,
                tail_quantile: false,
            });
        }

        // Both download metrics contribute to the current model. Path
        // latencies are diagnostic and cannot degrade the module for spread.
        for metric in &metrics {
            if PATH_LATENCY_METRICS.contains(&metric.key.as_str()) {
                continue;
            }
            let Some(cv) = metric.summary.cv else {
                continue;
            };
            if metric.summary.is_unstable(self.manifest.stability_cv_bound) {
                let warning = Warning {
                    code: WarningCode::HighVariance,
                    message: format!(
                        "`{}` varied by {:.0}% between repetitions (bound {:.0}%). The internet \
                         is shared; this usually means congestion on the path rather than a \
                         fault in the machine.",
                        metric.key,
                        cv * 100.0,
                        self.manifest.stability_cv_bound * 100.0
                    ),
                    metric_key: Some(metric.key.clone()),
                };
                reporter.warn(warning.clone());
                warnings.push(warning);
            }
        }

        // Exhaustion only indicates a measurement problem when it prevented
        // a planned attempt from completing. A skipped shape is reported here
        // and an incomplete stream is reported alongside that repetition.
        if curtailed {
            let warning = Warning {
                code: WarningCode::ValidationFailed,
                message: format!(
                    "The {} MiB HTTP response allowance was exhausted before every shape had been measured.",
                    TRANSFER_CEILING_BYTES >> 20
                ),
                metric_key: None,
            };
            reporter.warn(warning.clone());
            warnings.push(warning);
        }

        let mut context = serde_json::Map::new();
        context.insert("workload_version".into(), serde_json::Value::from(VERSION));
        context.insert(
            "build_target".into(),
            serde_json::Value::from(format!(
                "{}-{}",
                std::env::consts::ARCH,
                std::env::consts::OS
            )),
        );
        // Keep the historical comparability field's DNS meaning explicit.
        context.insert("ipv6_available".into(), reachable.resolved_ipv6.into());
        context.insert("reachability_used_ipv6".into(), reachable.ipv6.into());
        context.insert("latency_attempts".into(), latency_attempts.into());
        context.insert("download_attempts".into(), download_attempts.into());
        context.insert("jitter_derivation".into(), serde_json::json!({
            "source": "latency_attempts.paths[].connect_ms",
            "minimum_samples_per_path": MIN_SAMPLES,
            "operation": "median of per-path sample standard deviations of positive measured times"
        }));
        context.insert(
            "transfer".into(),
            serde_json::json!({
                "bytes_spent": budget.spent(),
                "preparation_bytes": preparation_bytes,
                "accounting": "HTTP response bytes read by the application, excluding transport and TLS overhead",
                "rate_window": "timed payload bytes over first body timer start to last completion",
                "ceiling_bytes": TRANSFER_CEILING_BYTES,
                "response_overhead_reserve_bytes": response_overhead_reserve(params),
                "download_bytes_per_stream": download_bytes(params),
                "parallel_streams": PARALLEL_STREAMS,
            }),
        );
        // Which endpoints were contacted, and whose they are. The methodology
        // requires the remote endpoint and its limitations be recorded per
        // measurement, so a reader knows whose network a number describes.
        context.insert(
            "endpoints".into(),
            serde_json::Value::Array(
                crate::network_endpoints::all()
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "host": e.host,
                            "operator": e.operator,
                            "role": format!("{:?}", e.role),
                        })
                    })
                    .collect(),
            ),
        );
        context.insert(
            "probe_failures".into(),
            serde_json::Value::from(failures as u64),
        );

        if !reachable.resolved_ipv6 {
            warnings.push(Warning {
                code: WarningCode::Informational,
                message: "The throughput endpoint returned no IPv6 address during preparation. DNS alone cannot establish IPv6 connectivity."
                    .to_string(),
                metric_key: None,
            });
        }

        Ok(ModuleOutput {
            metrics,
            warnings,
            context,
        })
    }
}

/// Keep one slot per requested stream, including failures. Losing a stream
/// must not turn the remaining rates into an apparent four-stream result.
fn download(
    request: &Request<'_>,
    budget: &Budget,
    streams: usize,
    bytes: u64,
    invalid_responses: &AtomicU64,
) -> Result<Vec<Option<Phases>>, ModuleError> {
    launch_group(
        streams,
        || Ok(std::thread::Builder::new()),
        || {
            if budget.exhausted() {
                return None;
            }
            let response = request(&THROUGHPUT_ENDPOINT, Some(bytes), budget);
            if response
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::InvalidData)
            {
                invalid_responses.fetch_add(1, Ordering::Relaxed);
            }
            response.ok()
        },
    )
}

/// Keep every worker out of the request path until the whole group exists.
/// A failed spawn drops the write guard with false and the scope joins all
/// started workers. An incomplete group must never send a partial workload.
fn launch_group<T: Send>(
    streams: usize,
    mut builder: impl FnMut() -> io::Result<std::thread::Builder>,
    job: impl Fn() -> T + Sync,
) -> Result<Vec<T>, ModuleError> {
    let launched = std::sync::RwLock::new(false);
    let failure = || ModuleError::Workload("download worker launch failed".into());
    std::thread::scope(|scope| {
        let mut ready = launched.write().map_err(|_| failure())?;
        let mut handles = Vec::with_capacity(streams);
        for _ in 0..streams {
            let handle = builder()
                .and_then(|thread| {
                    thread.spawn_scoped(scope, || {
                        let ready = *launched.read().ok()?;
                        ready.then(&job)
                    })
                })
                .map_err(|e| {
                    ModuleError::Workload(format!("download worker creation failed: {e}"))
                })?;
            handles.push(handle);
        }
        *ready = true;
        drop(ready);

        let mut output = Vec::with_capacity(streams);
        for handle in handles {
            if let Ok(Some(value)) = handle.join() {
                output.push(value);
            }
        }
        if output.len() != streams {
            return Err(failure());
        }
        Ok(output)
    })
}
fn download_record(
    sample: &MetricSample,
    group: &[Option<Phases>],
    response_bytes: u64,
) -> serde_json::Value {
    let origin = group
        .iter()
        .flatten()
        .filter_map(|p| p.body_window.map(|w| w.0))
        .min();
    let streams: Vec<_> = group
        .iter()
        .map(|stream| {
            let phases = stream.as_ref()?;
            let (start, end) = phases.body_window?;
            let origin = origin?;
            Some(serde_json::json!({
                "timed_bytes": phases.body_bytes,
                "received_bytes": phases.received_bytes,
                "start_ns": start.duration_since(origin).as_nanos(),
                "end_ns": end.duration_since(origin).as_nanos(),
                "truncated": phases.truncated,
                "ipv6": phases.ipv6
            }))
        })
        .collect();
    serde_json::json!({ "sample": sample, "streams": streams, "response_bytes": response_bytes })
}

fn phase_median(answers: &[Option<Phases>], phase: fn(&Phases) -> f64) -> f64 {
    let mut values: Vec<_> = answers
        .iter()
        .flatten()
        .map(phase)
        .filter(|v| *v > 0.0)
        .collect();
    median(&mut values).unwrap_or(0.0)
}

/// The same rule is used for all timed metrics and by offline verification.
/// Zero marks an attempt without a usable measurement. Genuine zero jitter
/// is meaningful and is handled separately.
fn measured_summary(samples: &[MetricSample]) -> Option<darcbench_protocol::stats::Summary> {
    let values: Vec<_> = samples
        .iter()
        .filter(|s| !s.warmup && s.value > 0.0)
        .map(|s| s.value)
        .collect();
    summarize(&values).filter(|s| s.n >= MIN_SAMPLES)
}

/// Variation of each path's round trip, summarised across paths.
///
/// Jitter has to be measured **within** an endpoint, not across endpoints. The
/// spread between a resolver 0.2 ms away and one 30 ms away is distance, not
/// jitter, and reporting it under this name would tell an operator their
/// network was unstable when it was merely diverse.
fn path_jitter(per_endpoint: &[Vec<f64>]) -> Option<darcbench_protocol::stats::Summary> {
    let spreads: Vec<f64> = per_endpoint
        .iter()
        .filter(|samples| samples.len() >= MIN_SAMPLES)
        .filter_map(|samples| summarize(samples).map(|s| s.stddev))
        .collect();
    summarize(&spreads)
}

/// The median across endpoints, averaging the two central values on an even
/// count.
///
/// The averaging is not a nicety here, it is the difference between a median
/// and an upper median, and the endpoint table has an *even* number of entries
/// by construction. With four endpoints returning connect times of 2, 3, 40 and
/// 41 ms, taking `values[len / 2]` returns 40 - the slower half's lower bound -
/// where the median is 21.5. Every repetition would be biased toward the
/// slowest endpoints, systematically understating a lower-is-better network
/// anchor. The rest of the workspace (`stats::summarize`, `sustained`, the
/// scoring model) already averages; this was the one place that did not.
fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    })
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::module::NullReporter;
    use darcbench_protocol::Profile;
    use std::cell::Cell;

    /// The endpoint table has an even number of entries, so the even case is
    /// the normal one rather than the corner one.
    #[test]
    fn the_endpoint_median_is_a_median_not_an_upper_median() {
        // Two nearby operators and two distant ones: the shape the multi-
        // endpoint design exists to produce.
        let mut four = [41.0, 2.0, 40.0, 3.0];
        assert_eq!(
            median(&mut four),
            Some(21.5),
            "an upper median would report 40 ms and bias every repetition toward the slower half"
        );

        let mut three = [3.0, 40.0, 2.0];
        assert_eq!(median(&mut three), Some(3.0));
        assert_eq!(median(&mut [][..]), None);
        assert_eq!(median(&mut [7.0]), Some(7.0));
        // Whatever the live table's size, a flat sample has to reduce to its
        // own value - the property an upper median also happens to satisfy, and
        // the reason the bias above went unnoticed.
        let count = 1 + crate::network_endpoints::LATENCY_ENDPOINTS.len();
        assert_eq!(median(&mut vec![1.0; count]), Some(1.0));
    }

    fn fast_params() -> ModuleParams {
        ModuleParams {
            warmup_reps: 1,
            measured_reps: 5,
            adaptive_cpu_memory: false,
            target_rep_ms: 200,
            threads: 1,
            facts: Default::default(),
            scratch_dir: None,
        }
    }

    #[test]
    fn module_id_constant_satisfies_the_grammar() {
        assert!(
            ModuleId::new(MODULE_ID).is_ok(),
            "MODULE_ID `{MODULE_ID}` violates the ModuleId grammar; the constructor would panic"
        );
    }

    #[test]
    fn manifest_is_well_formed() {
        let module = NetworkTransfer::new();
        let m = module.manifest();
        assert_eq!(m.id.as_str(), MODULE_ID);
        assert_eq!(m.version, VERSION);
        assert_eq!(
            m.safety_class,
            SafetyClass::UsesNetwork,
            "a module that talks to the internet must declare that it does"
        );
        assert_eq!(
            m.max_bytes_written, 0,
            "network.transfer must not write to disk"
        );
        assert_eq!(
            m.max_network_bytes, TRANSFER_CEILING_BYTES,
            "the declared network bound must be the ceiling actually enforced"
        );
        assert!(m.dependencies.is_empty());
        assert!(!m.validation.is_empty());
        let catalog: serde_json::Value = serde_json::from_str(include_str!(
            "../../../benchmarks/network/network.transfer.json"
        ))
        .expect("network manifest");
        assert_eq!(catalog["version"], VERSION);
        assert_eq!(catalog["transport"]["timeout_s"], TIMEOUT.as_secs());
        assert_eq!(
            catalog["transport"]["request_deadline_s"],
            REQUEST_TIMEOUT.as_secs()
        );
        assert_eq!(
            catalog["transport"]["socket_poll_ms"],
            CANCEL_POLL.as_millis() as u64
        );
        assert_eq!(catalog["validation"], serde_json::json!(m.validation));
        assert_eq!(catalog["limitations"], serde_json::json!(m.limitations));
        assert_eq!(
            catalog["derived_metrics"],
            serde_json::json!(["tcp_connect.jitter"])
        );
        assert!(!m.limitations.is_empty());
        assert!(
            m.limitations.iter().any(|l| l.contains("anycast")),
            "the single-CDN limitation is a methodology requirement and must be declared"
        );
        assert!(
            m.limitations
                .iter()
                .any(|l| l.to_lowercase().contains("packet loss")),
            "not measuring packet loss must be declared, not left implied"
        );
        assert!(m.stability_cv_bound > 0.0);
    }

    #[test]
    fn metric_keys_are_unique_and_in_the_reference_alphabet() {
        let keys: Vec<_> = metric_specs().iter().map(|s| s.key).collect();
        let unique: std::collections::BTreeSet<&&str> = keys.iter().collect();
        assert_eq!(keys.len(), unique.len());
        for key in keys {
            for segment in key.split('.') {
                let mut chars = segment.chars();
                assert!(
                    chars.next().is_some_and(|c| c.is_ascii_lowercase()),
                    "{key}"
                );
                assert!(
                    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                    "{key}"
                );
            }
        }
    }

    /// The stability exemption list must name metrics this module really
    /// produces, and must never grow to cover the ones that measure the machine.
    ///
    /// `PATH_LATENCY_METRICS` is a list of string keys, an arrangement its own
    /// comment defends on the grounds that it lives twenty lines from where the
    /// metrics are built. The price of that arrangement is that a rename or a
    /// typo makes an entry quietly stop matching, and the metric it was meant to
    /// exempt goes back to being judged for a fact about the endpoint's postcode.
    ///
    /// Nothing deterministic checked this before. The only thing exercising the
    /// exemption was a live-network test, which is how that test's own copy of
    /// the rule stayed at "jitter only" through the list widening to five - and
    /// then failed, intermittently and for real reasons, whenever somebody
    /// else's CDN was slow.
    #[test]
    fn the_stability_exemption_names_real_metrics_and_spares_no_throughput() {
        let produced = [
            "dns_resolve.mean",
            "tcp_connect.mean",
            "tcp_connect.jitter",
            "tls_handshake.mean",
            "ttfb.mean",
            "download.single",
            "download.multi",
        ];
        for exempt in PATH_LATENCY_METRICS {
            assert!(
                produced.contains(exempt),
                "`{exempt}` is exempt from the stability judgement but is not a metric this                  module produces, so the exemption silently does nothing"
            );
        }
        for throughput in ["download.single", "download.multi"] {
            assert!(
                !PATH_LATENCY_METRICS.contains(&throughput),
                "`{throughput}` measures this machine's networking and must stay judged;                  exempting it would hide the instability the module exists to report"
            );
        }
    }

    // --- the transfer ceiling ---------------------------------------------

    /// The ceiling is the mechanism that stops this being a traffic amplifier,
    /// so it is tested as a mechanism and not taken on trust.
    #[test]
    fn the_budget_never_grants_more_than_its_ceiling() {
        let budget = Budget::new(1000);
        assert_eq!(budget.reserve(400), 400);
        assert_eq!(budget.reserve(400), 400);
        // Only 200 left, so an over-large request is trimmed, not refused.
        assert_eq!(budget.reserve(400), 200);
        assert_eq!(budget.reserve(1), 0);
        assert!(budget.exhausted());
        assert_eq!(budget.spent(), 1000);
    }

    /// Spending the whole budget is the design working, not a fault.
    ///
    /// Found in the field, on all three hosts of the first `deep` corpus:
    /// `bytes_spent` equal to `ceiling_bytes` to the byte, all seven metrics
    /// present, nothing skipped - and every run `Partial`, because the module
    /// raised `ValidationFailed` saying "some measurements were cut short" on
    /// `budget.exhausted()`. `ValidationFailed` degrades a module, a degraded
    /// module makes the run `Partial`, and `Partial` is not rankable, so
    /// `network.transfer` disqualified every run it completed. `deep` and
    /// `standard` both contain it, so no profile could produce a rankable
    /// result at all.
    ///
    /// The confusion is between two different facts that `exhausted()` cannot
    /// tell apart: the budget is gone, and the budget ran out *before the work
    /// was done*. `download_bytes` sizes every transfer so the whole run fits
    /// exactly inside the ceiling - reaching it precisely is the intended
    /// outcome of that arithmetic, which this pins.
    #[test]
    fn a_run_that_spends_its_whole_budget_has_not_been_cut_short() {
        for profile in [
            Profile::Quick,
            Profile::Standard,
            Profile::Deep,
            Profile::Endurance,
        ] {
            let params = ModuleParams::for_profile(profile);
            let reps = (u64::from(params.warmup_reps) + u64::from(params.measured_reps)).max(1);
            let per_stream = download_bytes(&params);
            let planned = reps * (1 + PARALLEL_STREAMS as u64) * per_stream;

            let budget = Budget::new(TRANSFER_CEILING_BYTES);
            let mut granted = 0u64;
            let mut short = false;
            for _ in 0..(reps * (1 + PARALLEL_STREAMS as u64)) {
                let got = budget.reserve(per_stream);
                if got < per_stream {
                    short = true;
                }
                granted += got;
            }

            assert!(
                !short,
                "{profile:?} planned {planned} bytes and the ceiling trimmed a transfer, so a \
                 shape really would be cut short"
            );
            assert_eq!(
                granted, planned,
                "{profile:?} must receive every byte its own sizing asked for"
            );
            assert!(
                granted <= TRANSFER_CEILING_BYTES,
                "{profile:?} overshot the ceiling"
            );
        }
    }

    /// Four streams reserve concurrently; the ceiling must still hold exactly.
    #[test]
    fn the_budget_holds_under_concurrent_streams() {
        let ceiling = 10_000u64;
        let budget = Budget::new(ceiling);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..1000 {
                        budget.reserve(7);
                    }
                });
            }
        });
        assert_eq!(
            budget.spent(),
            ceiling,
            "concurrent reservations must total exactly the ceiling, never overshoot it"
        );
    }

    /// The module must fit inside its own ceiling on *every* profile.
    ///
    /// Regression: the download size was a constant, so a `deep` run wanted
    /// 560 MiB and an `endurance` run 1.3 GiB against a 512 MiB ceiling. The
    /// ceiling would have held - it is enforced - but the module would have
    /// spent the second half of every long run tripping its own emergency
    /// brake and withholding metrics, which is not a design, it is a bug that
    /// happens to be safe.
    #[test]
    fn every_profile_fits_inside_the_transfer_ceiling() {
        for profile in [
            Profile::Quick,
            Profile::Standard,
            Profile::Deep,
            Profile::Endurance,
            Profile::ReadOnly,
            Profile::Custom,
        ] {
            let params = ModuleParams::for_profile(profile);
            let reps = (params.warmup_reps + params.measured_reps) as u64;
            let per_stream = download_bytes(&params);
            let payload = per_stream * reps * (1 + PARALLEL_STREAMS as u64);
            let worst = payload + response_overhead_reserve(&params);
            assert!(
                worst <= TRANSFER_CEILING_BYTES,
                "{profile} would reserve {worst} bytes against a {TRANSFER_CEILING_BYTES} ceiling"
            );
            assert!(
                per_stream >= MIN_DOWNLOAD_BYTES,
                "{profile} scaled the download down to {per_stream} bytes, too small to time"
            );
            assert!(per_stream <= MAX_DOWNLOAD_BYTES, "{profile}");
        }
    }

    /// A transfer cut short by the ceiling or the endpoint is not a throughput
    /// measurement.
    ///
    /// Regression: the budget charged the full 64 KiB read buffer while TLS
    /// records deliver ~16 KiB, so it over-charged fourfold, exhausted the
    /// ceiling at a quarter of the intended volume and truncated every
    /// download. The surviving bytes divided by the sliver of a second they
    /// took were then reported as throughput - 652 Gbit/s, on a link that does
    /// about 0.7.
    #[test]
    fn a_truncated_or_immeasurable_transfer_has_no_rate() {
        let start = Instant::now();
        let good = Phases {
            body_bytes: 8 << 20,
            body_window: Some((start, start + Duration::from_millis(100))),
            ..Default::default()
        };
        assert!(download_rate(&[Some(good)]).is_some());
        for bad in [
            Phases {
                truncated: true,
                ..good
            },
            Phases {
                body_bytes: 32 * 1024,
                ..good
            },
            Phases {
                body_window: Some((start, start + Duration::from_millis(1))),
                ..good
            },
            Phases::default(),
        ] {
            assert!(download_rate(&[Some(bad)]).is_none());
            assert!(download_rate(&[Some(good), Some(good), Some(good), Some(bad)]).is_none());
        }
        assert!(download_rate(&[Some(good), Some(good), Some(good), None]).is_none());
        assert!(body_is_incomplete(7_999_999, 8_000_000));
        assert!(!body_is_incomplete(8_000_000, 8_000_000));
    }

    // --- address selection --------------------------------------------------

    #[test]
    fn address_selection_honours_the_requested_family_when_available() {
        let v4: SocketAddr = "1.2.3.4:443".parse().expect("v4");
        let v6: SocketAddr = "[2001:db8::1]:443".parse().expect("v6");

        assert_eq!(pick_address(&[v4, v6], true), Some(v6));
        assert_eq!(pick_address(&[v4, v6], false), Some(v4));
        // Falls back rather than failing when the preferred family is absent.
        assert_eq!(pick_address(&[v4], true), Some(v4));
        assert_eq!(pick_address(&[v6], false), Some(v6));
        assert_eq!(pick_address(&[], false), None);
    }

    /// An error page is not a download.
    ///
    /// Nothing checked the status line, so a 500 or a redirect body would be
    /// drained, timed and published as this machine's network throughput - the
    /// endpoint having a bad day reported as a property of the server under
    /// test.
    #[test]
    fn only_a_200_response_can_become_a_throughput_sample() {
        assert_eq!(
            http_status(b"HTTP/1.1 200 OK\r\nX: y\r\n\r\nbody"),
            Some(200)
        );
        assert_eq!(http_status(b"HTTP/1.0 200 OK\r\n\r\n"), Some(200));
        assert_eq!(
            http_status(b"HTTP/1.1 500 Internal Server Error\r\n"),
            Some(500)
        );
        assert_eq!(http_status(b"HTTP/1.1 302 Found\r\n"), Some(302));
        // Anything that is not an HTTP/1.x response is rejected outright rather
        // than guessed at.
        assert_eq!(http_status(b"HTTP/2 200\r\n"), None);
        assert_eq!(http_status(b"\x16\x03\x03garbage"), None);
        assert_eq!(http_status(b""), None);
    }

    #[test]
    fn downloads_need_an_unambiguous_byte_count() {
        let accepted = b"HTTP/1.1 200 OK\r\ncOnTeNt-LeNgTh: 4\r\n\r\nbody";
        assert_eq!(download_body_offset(accepted, 4), Some(accepted.len() - 4));
        for head in [
            "HTTP/1.1 200 OK\r\n\r\nbody",
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcde",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: +4\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.1 200 OK\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Encoding: gzip\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n",
            "HTTP/1.1 0200 OK\r\nContent-Length: 4\r\n\r\n",
            "HTTP/1.1 302 Found\r\nContent-Length: 4\r\n\r\n",
        ] {
            assert_eq!(download_body_offset(head.as_bytes(), 4), None, "{head:?}");
        }
    }

    #[test]
    fn late_or_cancelled_dns_answers_cannot_start_a_connection() {
        for cancel in [false, true] {
            let reporter = NullReporter::default();
            let clock = Cell::new(Instant::now());
            let now = || clock.get();
            let deadline = transfer_deadline(&reporter, &now);
            let lookup = deadline.blocking_phase(|_| {
                if cancel {
                    reporter.cancel();
                } else {
                    clock.set(deadline.end + Duration::from_secs(1));
                }
                Ok("resolved")
            });
            let error = lookup.unwrap_err();
            if !cancel {
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            }
            assert!(deadline
                .blocking_phase::<()>(|_| panic!("connected after DNS"))
                .is_err());
        }
    }

    #[test]
    fn socket_polls_share_the_idle_limit_and_shorten_at_the_request_deadline() {
        let reporter = NullReporter::default();
        let start = Instant::now();
        let clock = Cell::new(start);
        let now = || clock.get();
        let deadline = transfer_deadline(&reporter, &now);
        for (from, until) in [
            (start, start + TIMEOUT),
            (
                deadline.end - CANCEL_POLL * 2 - Duration::from_millis(1),
                deadline.end,
            ),
        ] {
            clock.set(from);
            let mut calls = 0;
            let result = deadline.socket_io(|wait| {
                assert_eq!(wait, CANCEL_POLL.min(until.duration_since(now())));
                assert!(!wait.is_zero());
                clock.set(now() + wait);
                let retry = [
                    io::ErrorKind::WouldBlock,
                    io::ErrorKind::TimedOut,
                    io::ErrorKind::Interrupted,
                ];
                calls += 1;
                Err(retry[calls % retry.len()].into())
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(now(), until);
            assert!(calls >= 3);
        }
    }

    #[test]
    fn progress_on_every_tls_record_cannot_renew_the_request_deadline() {
        let reporter = NullReporter::default();
        let clock = Cell::new(Instant::now());
        let now = || clock.get();
        let deadline = transfer_deadline(&reporter, &now);
        let one_byte = |wait| {
            clock.set(now() + wait);
            Ok(1)
        };
        while now() + CANCEL_POLL < deadline.end {
            assert_eq!(deadline.socket_io(one_byte).unwrap(), 1);
        }
        assert_eq!(
            deadline.socket_io(one_byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(now(), deadline.end);
        assert!(deadline
            .socket_io(|_| panic!("I/O after deadline"))
            .is_err());
    }

    #[test]
    fn cancellation_interrupts_a_socket_wait_without_retrying_the_operation() {
        let reporter = NullReporter::default();
        let deadline = transfer_deadline(&reporter, &Instant::now);
        let mut calls = 0;
        let error = deadline
            .socket_io(|_| {
                calls += 1;
                reporter.cancel();
                Err(io::ErrorKind::WouldBlock.into())
            })
            .unwrap_err();
        assert_eq!(calls, 1);
        assert_ne!(error.kind(), io::ErrorKind::Interrupted);
        assert!(deadline
            .socket_io(|_| panic!("I/O after cancellation"))
            .is_err());
    }

    #[test]
    fn buffered_response_bytes_are_charged_even_on_cancellation_or_a_late_final_read() {
        // Simulate a plaintext reader that never touches the underlying TCP
        // stream. The absolute deadline must also hold above rustls.
        struct Reader<F>(F);
        impl<F: FnMut()> Read for Reader<F> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                (self.0)();
                buf[0] = b'x';
                Ok(1)
            }
        }
        let opening = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nab";
        for (remaining_s, cancel, charged) in [(1, false, 1), (2, false, 2), (3, true, 1)] {
            let reporter = NullReporter::default();
            let clock = Cell::new(Instant::now());
            let now = || clock.get();
            let deadline = transfer_deadline(&reporter, &now);
            clock.set(deadline.end - Duration::from_secs(remaining_s));
            let mut reader = Reader(|| {
                clock.set(now() + Duration::from_secs(1));
                if cancel {
                    reporter.cancel();
                }
            });
            let budget = Budget::new(READ_CHUNK as u64);
            budget.reserve(opening.len() as u64);
            let error = finish_download(
                &mut reader,
                &budget,
                &mut opening.to_vec(),
                opening.len(),
                4,
                Phases::default(),
                deadline,
            )
            .unwrap_err();
            assert_eq!(budget.spent(), opening.len() as u64 + charged);
            if !cancel {
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            }
        }
    }

    #[test]
    fn a_matching_header_does_not_rescue_a_short_or_budget_limited_body() {
        let opening = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n12";
        for (tail, allowance, received) in
            [("3456", 4, 6), ("34", 4, 4), ("3456", 3, 5), ("", 4, 2)]
        {
            let budget = Budget::new(opening.len() as u64 + allowance);
            budget.reserve(opening.len() as u64);
            let mut buffer = opening.to_vec();
            let result = finish_download(
                &mut tail.as_bytes(),
                &budget,
                &mut buffer,
                opening.len(),
                6,
                Phases::default(),
                transfer_deadline(&NullReporter::default(), &Instant::now),
            )
            .expect("reader");
            assert_eq!(result.received_bytes, received);
            assert_eq!(result.body_bytes, received - 2);
            assert_eq!(result.truncated, received < 6);
            assert_eq!(budget.spent(), opening.len() as u64 + received - 2);
        }
    }

    /// Header bytes are protocol overhead, not payload.
    ///
    /// Counting the whole first read as body did two things at once: it added
    /// a few hundred header bytes to the total, and - because the body clock
    /// starts after that read - it credited the transfer with bytes that moved
    /// before the timer did. Both inflate the reported rate. The live path now
    /// retains those opening body bytes only for completeness accounting.
    #[test]
    fn the_body_starts_after_the_headers_not_at_the_first_byte() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";
        let offset = header_end(response).expect("boundary");
        assert_eq!(&response[offset..], b"body");
        assert_eq!(
            response.len() - offset,
            4,
            "only the payload counts towards the transfer"
        );

        // A bare-LF response is tolerated rather than failed over.
        let lf = b"HTTP/1.1 200 OK\nContent-Length: 2\n\nhi";
        assert_eq!(&lf[header_end(lf).expect("boundary")..], b"hi");

        // Headers that did not arrive in the first read are an error, not a
        // guess: guessing the boundary wrong is the defect being closed here.
        assert!(header_end(b"HTTP/1.1 200 OK\r\nContent-Len").is_none());
    }

    /// Every HTTP response read counts towards the application allowance.
    ///
    /// The first read of each connection used to be uncharged, and a latency
    /// probe performs exactly one read - so the uncharged share grew with the
    /// number of probes, which is the majority of connections in a run. A
    /// ceiling described as enforced rather than documented cannot be
    /// approximately right.
    #[test]
    fn the_budget_is_charged_before_any_byte_is_read() {
        let budget = Budget::new(READ_CHUNK as u64);
        // One connection's opening read exhausts a ceiling this size, which is
        // only true if that read is charged at all.
        assert_eq!(budget.reserve(READ_CHUNK as u64), READ_CHUNK as u64);
        assert!(budget.exhausted());
        assert_eq!(
            budget.reserve(1),
            0,
            "a probe that cannot be paid for must not be issued"
        );
    }

    #[test]
    fn throughput_is_computed_from_body_bytes_and_body_time_only() {
        let start = Instant::now();
        let stream = |delay_ms| {
            let first = start + Duration::from_millis(delay_ms);
            Some(Phases {
                body_bytes: 1_000_000,
                body_window: Some((first, first + Duration::from_millis(500))),
                dns_ms: 500.0,
                connect_ms: 500.0,
                tls_ms: 500.0,
                ttfb_ms: 500.0,
                ..Default::default()
            })
        };
        assert_eq!(download_rate(&[stream(0)]), Some(16.0));
        assert_eq!(download_rate(&[stream(0); 4]), Some(64.0));
        // Four half-second streams spanning one second transferred four MB.
        // Neither summing rates (64) nor averaging them (16) is correct.
        assert_eq!(
            download_rate(&[stream(200), stream(500), stream(0), stream(400)]),
            Some(32.0)
        );
        assert_eq!(
            download_rate(&[stream(0), stream(500), stream(1000), stream(1500)]),
            Some(16.0)
        );
    }

    #[test]
    fn refusing_a_download_worker_joins_the_group_without_sending_a_request() {
        for denied in [0, 2, 3] {
            let attempts = AtomicU64::new(0);
            let mut builders = 0;
            let result = launch_group(
                PARALLEL_STREAMS,
                || {
                    builders += 1;
                    if builders == denied + 1 {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    Ok(std::thread::Builder::new())
                },
                || attempts.fetch_add(1, Ordering::Relaxed),
            );
            assert!(matches!(result, Err(ModuleError::Workload(_))));
            assert_eq!(builders, denied + 1);
            assert_eq!(attempts.into_inner(), 0);
        }
    }

    #[test]
    fn a_timed_out_stream_keeps_its_slot_and_charge_and_invalidates_the_rate() {
        let budget = Budget::new(TRANSFER_CEILING_BYTES);
        let calls = AtomicU64::new(0);
        let invalid = AtomicU64::new(0);
        let start = Instant::now();
        let group = download(
            &|_, _, budget| {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    budget.reserve(128);
                    return Err(io::ErrorKind::TimedOut.into());
                }
                budget.reserve(MIN_DOWNLOAD_BYTES + 128);
                Ok(Phases {
                    received_bytes: MIN_DOWNLOAD_BYTES,
                    body_bytes: MIN_DOWNLOAD_BYTES,
                    body_window: Some((start, start + Duration::from_secs(1))),
                    ..Default::default()
                })
            },
            &budget,
            PARALLEL_STREAMS,
            MIN_DOWNLOAD_BYTES,
            &invalid,
        )
        .expect("all download workers launched");
        assert_eq!(invalid.into_inner(), 0);
        assert!(download_rate(&group).is_none());
        let sample = MetricSample {
            rep: 0,
            warmup: false,
            value: 0.0,
            duration_ms: REQUEST_TIMEOUT.as_secs_f64() * 1000.0,
        };
        let record = download_record(&sample, &group, budget.spent());
        let streams = record["streams"].as_array().unwrap();
        assert_eq!(streams.len(), PARALLEL_STREAMS);
        assert_eq!(streams.iter().filter(|s| s.is_null()).count(), 1);
        assert_eq!(record["response_bytes"], 4 * 128 + 3 * MIN_DOWNLOAD_BYTES);
    }

    #[test]
    fn an_unreachable_network_fails_the_module_rather_than_scoring_zero() {
        let calls = AtomicU64::new(0);
        let error = NetworkTransfer::new()
            .run_with(
                &fast_params(),
                &NullReporter::default(),
                &|_, bytes, budget| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    assert!(bytes.is_none());
                    assert_eq!(budget.spent(), 0);
                    Err(std::io::Error::other("offline"))
                },
            )
            .expect_err("reachability must fail");
        assert!(matches!(error, ModuleError::Precondition(s) if s.contains("reachable")));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancellation_before_preparation_makes_no_request() {
        let reporter = NullReporter::default();
        reporter.cancel();
        let result = NetworkTransfer::new().run_with(&fast_params(), &reporter, &|_, _, _| {
            panic!("cancelled before reachability")
        });
        assert!(matches!(result, Err(ModuleError::Cancelled)));
    }

    #[test]
    fn cancellation_during_reachability_probes_or_downloads_stops_the_module() {
        let params = fast_params();
        let reps = u64::from(params.warmup_reps + params.measured_reps);
        let first_download = 1 + reps * (1 + LATENCY_ENDPOINTS.len() as u64);
        let last_download = first_download + reps * (1 + PARALLEL_STREAMS as u64) - 1;
        for stop in [0, 1, first_download, last_download] {
            let reporter = NullReporter::default();
            let calls = AtomicU64::new(0);
            let result = NetworkTransfer::new().run_with(&params, &reporter, &|_, _, _| {
                if calls.fetch_add(1, Ordering::Relaxed) == stop {
                    reporter.cancel();
                    return Err(io::Error::other("cancelled during a request"));
                }
                Ok(Phases {
                    dns_ms: 1.0,
                    connect_ms: 1.0,
                    tls_ms: 1.0,
                    ttfb_ms: 1.0,
                    ..Default::default()
                })
            });
            assert!(matches!(result, Err(ModuleError::Cancelled)));
            assert_eq!(calls.load(Ordering::Relaxed), stop + 1);
        }
    }

    /// Exercise the production repetition loop without DNS, TCP, TLS, sleeps
    /// or response bodies. The mock charges the real shared application budget.
    fn simulated_run(failed_multi_reps: u64) -> ModuleOutput {
        let params = fast_params();
        let probes = AtomicU64::new(0);
        let downloads = AtomicU64::new(0);
        let epoch = Instant::now();
        let single_count = u64::from(params.warmup_reps + params.measured_reps);
        let path_count = (1 + LATENCY_ENDPOINTS.len()) as u64;
        let partial = failed_multi_reps > 0;
        let output = NetworkTransfer::new()
            .run_with(&params, &NullReporter::default(), &|_, bytes, budget| {
                if let Some(bytes) = bytes {
                    let i = downloads.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(budget.reserve(bytes + 128), bytes + 128);
                    let mut seconds = 1;
                    let mut truncated = false;
                    if i < single_count {
                        seconds = [1, 1, 9, 2, 8, 3][i as usize];
                    } else {
                        let index = i - single_count;
                        let rep = index / PARALLEL_STREAMS as u64;
                        truncated = (1..=failed_multi_reps).contains(&rep)
                            && index.is_multiple_of(PARALLEL_STREAMS as u64);
                    }
                    return Ok(Phases {
                        body_bytes: bytes - 64 - u64::from(truncated),
                        received_bytes: bytes - u64::from(truncated),
                        body_window: Some((epoch, epoch + Duration::from_secs(seconds))),
                        truncated,
                        ..Default::default()
                    });
                }
                let i = probes.fetch_add(1, Ordering::Relaxed);
                assert_eq!(budget.reserve(128), 128);
                // The first call is reachability. Fail the primary endpoint
                // on the first measured repetition only.
                if partial && i == 1 + path_count {
                    return Err(std::io::Error::other("primary unavailable"));
                }
                let rep = i.saturating_sub(1) / path_count;
                let ms = if rep == 0 { 999.0 } else { rep as f64 };
                Ok(Phases {
                    dns_ms: ms,
                    connect_ms: ms,
                    tls_ms: ms,
                    ttfb_ms: ms,
                    resolved_ipv6: true,
                    ..Default::default()
                })
            })
            .expect("scripted output");
        let streams = single_count * (1 + PARALLEL_STREAMS as u64);
        let spent =
            (1 + path_count * single_count) * 128 + streams * (download_bytes(&params) + 128);
        assert_eq!(output.context["transfer"]["bytes_spent"], spent);
        assert!(spent <= TRANSFER_CEILING_BYTES);
        output
    }

    #[test]
    fn all_timed_metrics_keep_warmups_and_reproduce_their_summary() {
        let output = simulated_run(0);
        assert_eq!(output.metrics.len(), 7);
        for metric in &output.metrics {
            if metric.key == "tcp_connect.jitter" {
                assert_eq!(metric.summary.n, 1 + LATENCY_ENDPOINTS.len());
                assert!(metric.measures_dispersion && metric.samples.is_empty());
                assert!((metric.value - 2.5_f64.sqrt()).abs() < 1e-12);
                continue;
            }
            assert_eq!(metric.samples.len(), 6);
            assert_eq!(metric.summary.n, 5);
            assert!(metric.samples[0].warmup);
            assert_eq!(metric.samples[1].rep, 0);
            assert_eq!(
                metric.outliers,
                metric_outlier_indices(&metric.samples, 3.5)
            );
            let values: Vec<_> = metric.samples[1..].iter().map(|s| s.value).collect();
            assert_eq!(summarize(&values).as_ref(), Some(&metric.summary));
            if PATH_LATENCY_METRICS.contains(&metric.key.as_str()) {
                assert_eq!(metric.value, 3.0);
                assert_eq!(metric.samples[0].value, 999.0);
            }
        }
        let high_variance: Vec<_> = output
            .warnings
            .iter()
            .filter(|w| w.code == WarningCode::HighVariance)
            .map(|w| w.metric_key.as_deref())
            .collect();
        assert_eq!(high_variance, [Some("download.single")]);
    }

    // The request double advances body and phase clocks, not Instant::now().
    // Give the enclosing serial calls matching windows without sleeping.
    fn set_attempt_ms(
        module: &mut darcbench_protocol::ModuleResult,
        key: &str,
        index: usize,
        ms: f64,
    ) {
        let latency = key == TCP_MEAN.key;
        let attempts = if latency {
            module.context.get_mut("latency_attempts").unwrap()
        } else {
            &mut module.context.get_mut("download_attempts").unwrap()[key]
        };
        attempts[index]["sample"]["duration_ms"] = ms.into();
        for m in &mut module.metrics {
            if !m.samples.is_empty()
                && (m.key == key || (latency && PATH_LATENCY_METRICS.contains(&m.key.as_str())))
            {
                m.samples[index].duration_ms = ms;
            }
        }
    }

    fn align_test_clocks(module: &mut darcbench_protocol::ModuleResult) {
        let mut elapsed_ms = 0.0;
        for (i, secs) in [1, 1, 9, 2, 8, 3].into_iter().enumerate() {
            let probe_ms = if i == 0 {
                16.0 * 999.0
            } else {
                (16.0 * i as f64).max(20.0)
            };
            for (key, ms) in [
                (TCP_MEAN.key, probe_ms),
                ("download.single", f64::from(secs * 1000)),
                ("download.multi", 1000.0),
            ] {
                set_attempt_ms(module, key, i, ms);
                elapsed_ms += ms;
            }
        }
        module.duration_ms = elapsed_ms;
        module
            .warnings
            .retain(|w| !w.message.contains("below the 20 ms floor"));
    }

    fn accepts(b: &darcbench_report::Bundle) -> bool {
        darcbench_report::validate_bundle(b, false).evidence.is_ok()
    }

    #[test]
    fn network_clocks_must_fit_the_serial_module_window() {
        let mut b = simulated_bundle(0);
        assert!(accepts(&b));
        b.modules[0].duration_ms -= 0.001;
        assert!(!accepts(&b));
    }

    #[test]
    fn network_duplicate_samples_cannot_hide_an_impossible_phase_clock() {
        for (key, index, ms) in [
            (TCP_MEAN.key, 0, 15_983.999),
            (TCP_MEAN.key, 5, 79.999),
            ("download.single", 2, 8_999.999),
            ("download.multi", 0, 999.999),
        ] {
            let mut b = simulated_bundle(0);
            set_attempt_ms(&mut b.modules[0], key, index, ms);
            assert!(!accepts(&b), "{key}/{index}");
        }
    }

    #[test]
    fn short_measured_network_clock_needs_the_harness_warning() {
        let mut b = simulated_bundle(0);
        set_attempt_ms(&mut b.modules[0], TCP_MEAN.key, 1, 19.0);
        assert!(!accepts(&b));
        b.modules[0].warnings.push(Warning {
            code: WarningCode::ValidationFailed,
            metric_key: Some(TCP_MEAN.key.into()),
            message: "short measured clock".into(),
        });
        b.modules[0].status = darcbench_protocol::metrics::ModuleStatus::Degraded;
        assert!(accepts(&b));
    }

    fn reprice(b: &mut darcbench_report::Bundle, key: &str, bytes: u64) {
        let ctx = &mut b.modules[0].context;
        let field = match key {
            "preparation" => &mut ctx.get_mut("transfer").unwrap()["preparation_bytes"],
            "latency" => &mut ctx.get_mut("latency_attempts").unwrap()[0]["response_bytes"],
            key => &mut ctx.get_mut("download_attempts").unwrap()[key][0]["response_bytes"],
        };
        let old = field.as_u64().unwrap();
        *field = bytes.into();
        let spent = &mut ctx.get_mut("transfer").unwrap()["bytes_spent"];
        *spent = (spent.as_u64().unwrap() - old + bytes).into();
    }

    #[test]
    fn response_accounting_includes_received_headers_and_caps_the_opening_read() {
        let header = b"HTTP/1.1 200\r\nContent-Length:8388608\r\n\r\n".len() as u64;
        let payload = MAX_DOWNLOAD_BYTES;
        for (key, min, max) in [
            ("preparation", 13, READ_CHUNK as u64),
            ("latency", 4 * 13, 4 * READ_CHUNK as u64),
            (
                "download.single",
                payload + header,
                payload - 64 + READ_CHUNK as u64,
            ),
            (
                "download.multi",
                4 * (payload + header),
                4 * (payload - 64 + READ_CHUNK as u64),
            ),
        ] {
            let mut b = simulated_bundle(0);
            for (bytes, ok) in [(min - 1, false), (min, true), (max, true), (max + 1, false)] {
                reprice(&mut b, key, bytes);
                assert_eq!(accepts(&b), ok, "{key}/{bytes}");
            }
        }
    }

    #[test]
    fn an_absent_stream_can_still_have_consumed_response_bytes() {
        let mut b = simulated_bundle(1);
        let attempt =
            &mut b.modules[0].context.get_mut("download_attempts").unwrap()["download.multi"][1];
        let truncated = attempt["streams"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|s| s["truncated"] == true)
            .unwrap();
        *truncated = serde_json::Value::Null;
        assert!(accepts(&b));
    }

    #[test]
    fn a_slow_probe_cannot_outlive_its_request_deadline() {
        let mut b = simulated_bundle(0);
        // This non-primary TLS time has no effect on the reported medians.
        set_attempt_ms(&mut b.modules[0], TCP_MEAN.key, 1, 61_000.0);
        b.modules[0].duration_ms += 61_000.0;
        let set = |b: &mut darcbench_report::Bundle, ms: f64| {
            b.modules[0].context.get_mut("latency_attempts").unwrap()[1]["paths"][1]["tls_ms"] =
                ms.into();
        };
        set(&mut b, 59_996.999);
        assert!(accepts(&b));
        set(&mut b, 59_997.0);
        assert!(!accepts(&b));
    }

    #[test]
    fn mixed_download_families_withhold_only_the_affected_series() {
        let mut b = simulated_bundle(0);
        let unstable = |b: &darcbench_report::Bundle| {
            let diagnostics = darcbench_report::performance_diagnostics(b);
            diagnostics
                .metrics
                .into_iter()
                .filter(|m| !m.consistent_series)
                .map(|m| {
                    assert!(m.retention.is_none());
                    m.key
                })
                .collect::<Vec<_>>()
        };
        let ctx = &mut b.modules[0].context;
        ctx.get_mut("download_attempts").unwrap()["download.multi"][0]["streams"][0]["ipv6"] =
            true.into();
        assert!(accepts(&b));
        assert!(unstable(&b).is_empty(), "warm-ups did not contribute");
        b.modules[0].context.get_mut("download_attempts").unwrap()["download.multi"][3]
            ["streams"][1]["ipv6"] = true.into();
        assert!(accepts(&b));
        assert_eq!(unstable(&b), ["network.transfer/download.multi"]);
    }

    #[test]
    fn changing_probe_composition_cannot_masquerade_as_short_retention() {
        let mut b = simulated_bundle(0);
        // The mock gives all paths equal phase times within a repetition.
        // Removing a responder changes the population without changing any
        // summary or byte count. A failed probe may consume a response.
        b.modules[0].context.get_mut("latency_attempts").unwrap()[2]["paths"][2] =
            serde_json::Value::Null;
        b.modules[0]
            .context
            .insert("probe_failures".into(), 1.into());
        let paths = vec![
            vec![1., 2., 3., 4., 5.],
            vec![1., 2., 3., 4., 5.],
            vec![1., 3., 4., 5.],
            vec![1., 2., 3., 4., 5.],
        ];
        let jitter = b.modules[0]
            .metrics
            .iter_mut()
            .find(|m| m.key == TCP_JITTER.key)
            .unwrap();
        jitter.summary = path_jitter(&paths).unwrap();
        jitter.value = jitter.summary.median;
        assert!(accepts(&b));
        let diagnostics = darcbench_report::performance_diagnostics(&b);
        let unresolved: Vec<_> = diagnostics
            .metrics
            .iter()
            .filter(|m| !m.consistent_series)
            .map(|m| m.key.as_str())
            .collect();
        assert_eq!(
            unresolved,
            [
                "network.transfer/dns_resolve.mean",
                "network.transfer/tcp_connect.mean"
            ]
        );
    }

    #[test]
    fn network_evidence_requires_the_declared_path_order_and_address_families() {
        let b = simulated_bundle(0);
        let mut reordered = b.clone();
        reordered.modules[0]
            .context
            .get_mut("endpoints")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .swap(1, 2);
        assert!(!accepts(&reordered));
        let mut missing = b.clone();
        missing.modules[0]
            .context
            .get_mut("latency_attempts")
            .unwrap()[1]["paths"][0]
            .as_object_mut()
            .unwrap()
            .remove("ipv6");
        assert!(!accepts(&missing));
        let mut missing = b.clone();
        missing.modules[0]
            .context
            .get_mut("download_attempts")
            .unwrap()["download.multi"][2]["streams"][3]["ipv6"] = "false".into();
        assert!(!accepts(&missing));
        let mut impossible = b;
        let ctx = &mut impossible.modules[0].context;
        ctx.insert("reachability_used_ipv6".into(), true.into());
        assert!(accepts(&impossible));
        impossible.modules[0]
            .context
            .insert("ipv6_available".into(), false.into());
        assert!(!accepts(&impossible));
    }

    fn simulated_bundle(failed_reps: u64) -> darcbench_report::Bundle {
        use darcbench_protocol::metrics::ModuleStatus;

        // Borrow an envelope only. No stored measurement is passed off as a
        // v3 sample and no signing identity is needed for local validation.
        let mut bundle: darcbench_report::Bundle = serde_json::from_str(include_str!(
            "../../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json"
        ))
        .expect("bundle");
        bundle.signature = None;
        bundle.modules.retain(|m| m.module.id.as_str() == MODULE_ID);
        let module = &mut bundle.modules[0];
        let output = simulated_run(failed_reps);
        module.module.version = VERSION.into();
        bundle.run.modules = vec![module.module.clone()];
        bundle.run.profile = darcbench_protocol::Profile::Custom;
        bundle.run.workload_profile = Some(darcbench_protocol::Profile::Quick);
        bundle.run.environment_digest = bundle.environment.performance_digest();
        module.metrics = output.metrics;
        module.context = output.context;
        module.warnings = output.warnings;
        align_test_clocks(module);
        module.status = if module.warnings.iter().any(|w| w.code.degrades_result()) {
            ModuleStatus::Degraded
        } else {
            ModuleStatus::Completed
        };
        // Include the real JSON round trip. Timers and rates must survive it.
        serde_json::from_slice(&serde_json::to_vec(&bundle).unwrap()).unwrap()
    }

    #[test]
    fn offline_verification_reconstructs_simulated_paths_and_download_groups() {
        for failed in [0, 1, 3] {
            let bundle = simulated_bundle(failed);
            let counts = darcbench_report::validate_bundle(&bundle, false)
                .evidence
                .expect("verified");
            assert_eq!(counts.sampled_metrics, if failed == 3 { 5 } else { 6 });
            assert_eq!(counts.summary_only_metrics, 1);
            assert!(counts.all_contracts_checked());
        }
    }

    #[test]
    fn simulated_network_rejects_wrong_units_missing_and_unexpected_metrics() {
        let original = simulated_bundle(0);
        assert_eq!(original.modules[0].metrics.len(), 7);
        for (index, metric) in original.modules[0].metrics.iter().enumerate() {
            for change in [
                "key",
                "unit",
                "direction",
                "tail",
                "dispersion",
                "omit",
                "repeat",
            ] {
                let mut b = original.clone();
                let metrics = &mut b.modules[0].metrics;
                let m = &mut metrics[index];
                match change {
                    "key" => m.key.push_str(".extra"),
                    "unit" => m.unit.push_str("/s"),
                    "direction" => {
                        m.direction = match m.direction {
                            darcbench_protocol::Direction::HigherIsBetter => {
                                darcbench_protocol::Direction::LowerIsBetter
                            }
                            darcbench_protocol::Direction::LowerIsBetter => {
                                darcbench_protocol::Direction::HigherIsBetter
                            }
                        }
                    }
                    "tail" => m.tail_quantile = !m.tail_quantile,
                    "dispersion" => m.measures_dispersion = !m.measures_dispersion,
                    "omit" => {
                        metrics.remove(index);
                    }
                    _ => metrics.push(metric.clone()),
                }
                assert!(
                    darcbench_report::validate_bundle(&b, false)
                        .evidence
                        .is_err(),
                    "{}: {change}",
                    metric.key
                );
            }
        }
        let mut wrong_profile = original;
        wrong_profile.run.profile = darcbench_protocol::Profile::Deep;
        assert!(darcbench_report::validate_bundle(&wrong_profile, false)
            .evidence
            .is_err());
    }

    #[test]
    fn unchanged_summaries_cannot_hide_altered_network_evidence() {
        let original = simulated_bundle(1);
        let invalid = |bundle: &darcbench_report::Bundle| {
            let result = darcbench_report::validate_bundle(bundle, false);
            assert_eq!(
                result.verdict.state,
                darcbench_protocol::ResultState::Invalid
            );
            assert!(result.evidence.unwrap_err().field.starts_with("context."));
        };
        for (field, value) in [
            ("ceiling_bytes", TRANSFER_CEILING_BYTES + 1),
            ("bytes_spent", 0),
            ("download_bytes_per_stream", 1),
        ] {
            let mut bundle = original.clone();
            bundle.modules[0].context.get_mut("transfer").unwrap()[field] = value.into();
            invalid(&bundle);
        }
        for (field, value) in [
            ("timed_bytes", 1_u64),
            ("received_bytes", 1),
            ("end_ns", 2_000_000_000),
            ("start_ns", 2_000_000_000),
        ] {
            let mut bundle = original.clone();
            bundle.modules[0]
                .context
                .get_mut("download_attempts")
                .unwrap()["download.multi"][2]["streams"][0][field] = value.into();
            invalid(&bundle);
        }
        let mut bundle = original.clone();
        bundle.modules[0]
            .context
            .get_mut("latency_attempts")
            .unwrap()[2]["paths"][0]["connect_ms"] = 1000.into();
        invalid(&bundle);
        let mut bundle = original.clone();
        bundle.modules[0].warnings.clear();
        let missing = darcbench_report::validate_bundle(&bundle, false);
        assert_eq!(missing.evidence.unwrap_err().field, "module.status");
        bundle.modules[0].status = darcbench_protocol::metrics::ModuleStatus::Completed;
        invalid(&bundle);
        let mut bundle = original;
        let streams = bundle.modules[0]
            .context
            .get_mut("download_attempts")
            .unwrap()["download.multi"][1]["streams"]
            .as_array_mut()
            .unwrap();
        let incomplete = streams.iter_mut().find(|v| v["truncated"] == true).unwrap();
        incomplete["truncated"] = false.into();
        invalid(&bundle);
    }

    #[test]
    fn partial_attempts_stay_aligned_and_degrade_the_download() {
        let output = simulated_run(1);
        let tcp = output.metric("tcp_connect.mean").expect("tcp");
        for key in ["dns_resolve.mean", "tls_handshake.mean", "ttfb.mean"] {
            let metric = output.metric(key).expect("phase");
            for (phase, clock) in metric.samples.iter().zip(&tcp.samples) {
                assert_eq!(phase.rep, clock.rep);
                assert_eq!(phase.warmup, clock.warmup);
                assert_eq!(phase.duration_ms, clock.duration_ms);
            }
            if key != "dns_resolve.mean" {
                assert_eq!(metric.samples[1].value, 0.0);
                assert_eq!(metric.samples[2].value, 2.0);
                assert_eq!(metric.summary.n, 4);
            }
        }
        assert_eq!(output.context["probe_failures"], 1);
        assert!(output.context["latency_attempts"][1]["paths"][0].is_null());
        let multi = output.metric("download.multi").expect("multi");
        assert_eq!(multi.samples[1].value, 0.0);
        assert_eq!(multi.summary.n, 4);
        assert!(output.warnings.iter().any(|w| {
            w.code == WarningCode::ValidationFailed
                && w.metric_key.as_deref() == Some("download.multi")
                && w.message.contains("unusable measured attempts")
        }));
    }

    #[test]
    fn an_unmeasurable_link_cannot_publish_a_survivors_rate() {
        let output = simulated_run(3);
        assert!(output.metric("download.multi").is_none());
        let attempts = output.context["download_attempts"]["download.multi"]
            .as_array()
            .expect("attempts");
        assert_eq!(attempts.len(), 6);
        assert_eq!(attempts[1]["sample"]["value"], 0.0);
        assert_eq!(attempts[1]["streams"].as_array().expect("streams").len(), 4);
        assert!(attempts[1]["streams"]
            .as_array()
            .unwrap()
            .iter()
            .any(|stream| stream["truncated"] == true));
    }

    #[test]
    fn duration_estimates_keep_fractional_mib_and_use_decimal_megabits() {
        let module = NetworkTransfer::new();
        for (profile, seconds) in [
            (Profile::Quick, 107),
            (Profile::Standard, 160),
            (Profile::Deep, 226),
        ] {
            let params = ModuleParams::for_profile(profile);
            assert_eq!(module.estimated_duration_s(&params), seconds, "{profile:?}");
        }
    }
}
