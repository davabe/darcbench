//! The two-machine load-generation session, as running code.
//!
//! [`darcbench_protocol::external`] is the wire contract and the reasoning
//! behind it - why consent rather than access control, and why the target does
//! not believe the generator. This module is the two ends of that contract:
//! [`TargetSession`] on the machine being measured, [`Driver`] on the machine
//! producing the load.
//!
//! # The shape of a session
//!
//! ```text
//!   target machine                          generator machine
//!   --------------                          -----------------
//!   darcbench web-target --bind 10.0.0.5
//!     starts the origin (token-gated)
//!     starts the control listener
//!     prints ONE ticket string  ────────►   operator carries it by hand
//!                                           darcbench web-drive --ticket ...
//!                                             SessionOffer::accept
//!     proves the live offer and TTL   ◄──────► fresh challenge on the origin
//!                                             load, through crate::loadgen
//!     origin counts what it answered  ◄───    POST /report
//!     SessionReport::reconcile
//!     the run's numbers, or a refusal
//! ```
//!
//! # Why the offer is carried by hand and not fetched
//!
//! The obvious design gives the target a `GET /session` endpoint the generator
//! calls with its token. That endpoint would be a thing on the network that
//! answers questions about the session, and every such thing is a surface: it
//! can be probed, it can be timed, its error messages distinguish "wrong token"
//! from "no session here".
//!
//! The offer is not secret and it is not large. Printing it once, as part of
//! the same string that carries the token, removes the endpoint entirely - the
//! operator was already going to copy a secret between two machines, and the
//! offer rides along at no extra cost to them. A portable ticket alone says
//! nothing about the current listener. Each phase therefore requires a fresh
//! authenticated proof of the same offer, on the actual object port.
//!
//! # Why the control listener is separate from the origin
//!
//! [`crate::web_origin`] parses a request target into a byte count and refuses
//! anything carrying a body. That is a real property - it is what makes path
//! traversal not arise for that module rather than merely be handled by it -
//! and accepting a JSON document would end it.
//!
//! So the report goes to a second listener, on the same interface, on its own
//! OS-assigned port, sharing the origin's TLS configuration so that a session
//! the operator asked to encrypt is encrypted on both channels. The origin
//! stays a thing that serves bytes.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use darcbench_protocol::external::{
    AcceptedSession, GeneratorIdentity, LatencySummary, LoadRequest, Refusal, ReportRejected,
    SessionOffer, SessionReport, SessionToken, ShapeReport, EXTERNAL_PROTOCOL_VERSION,
    MAX_EXTERNAL_BODY_BYTES, MAX_SESSION_SECS, MIN_SESSION_SECS,
};

use crate::loadgen::{self, LoadOutcome, LoadPlan};
use crate::session_consent::{self, object_token, report_token, Consent};
use crate::web_connection::{stop_listening, Connection, Socket};
use crate::web_origin::{Bind, Origin, OriginConfig, OriginError};
use crate::web_static::{self, Reuse};

/// Longest control request this listener will read, head and body together.
///
/// A report is a few hundred bytes per shape and there are five shapes. Sixty
/// four kilobytes is two orders of magnitude of headroom and is still a bound,
/// which is the point: this listener is reachable by anyone who finds the port,
/// and an unbounded read from a socket is not something to write twice.
const MAX_CONTROL_BYTES: usize = 64 * 1024;

/// Hex-encoded ticket length, excluding a trailing newline.
pub const MAX_TICKET_CHARS: usize = 16 * 1024;

/// How long the control listener will wait for a peer to finish a request.
///
/// Peers are served one at a time, so a connection that says nothing makes the
/// generator wait behind it. Only a peer that has shown the token is given the
/// time a report needs on a slow link.
const CONTROL_TIMES: ControlTimes = ControlTimes {
    head: Duration::from_secs(3),
    report: Duration::from_secs(30),
};

#[derive(Clone, Copy)]
struct ControlTimes {
    /// The TLS handshake, the head, and the whole of an unauthorised request.
    head: Duration,
    /// An authorised request, counted from the same start.
    report: Duration,
}

/// Pause after a failed `accept`, which may repeat until a file is closed.
const ACCEPT_PAUSE: Duration = Duration::from_millis(10);

/// Pause between two attempts to deliver the same report.
const RETRY_PAUSE: Duration = Duration::from_millis(500);

/// How long the generator will wait for the target to accept its report.
///
/// Longer than the read deadline, because the target reconciles before it
/// answers and a generator that gave up early would lose the verdict on a run
/// that had already succeeded.
const REPORT_TIMEOUT: Duration = Duration::from_secs(60);

/// The path the report is posted to. One endpoint, and this is it.
const REPORT_PATH: &str = "/report";

/// The header carrying the session token, matching the origin's.
const TOKEN_HEADER: &str = "x-darcbench-session";

// ---------------------------------------------------------------------------
// The ticket
// ---------------------------------------------------------------------------

/// Everything the generator needs, in one string a human can carry.
///
/// Serialised as JSON and hex-encoded rather than printed as JSON directly.
/// The reason is mundane and matters: a human copying this out of a terminal
/// must get all of it or none of it, and a blob with no spaces or newlines
/// survives a double-click, a chat window and an SSH scrollback in a way a
/// pretty-printed object does not.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    /// Where the origin listens.
    pub origin: SocketAddr,
    /// Where the report is posted.
    pub control: SocketAddr,
    /// The master secret. Both channels use separate derived credentials.
    ///
    /// Serialised as hex through [`SessionToken`]'s printed form, so a ticket
    /// in a log is as bad as a token in a log - which is why neither this type
    /// nor the token prints itself in `Debug`.
    #[serde(with = "token_hex")]
    pub token: SessionToken,
    /// What the target is offering.
    pub offer: SessionOffer,
}

/// Serialises a [`SessionToken`] through its hex form.
mod token_hex {
    use darcbench_protocol::external::SessionToken;
    use serde::{Deserialize, Deserializer, Serializer};
    use std::str::FromStr;

    pub(super) fn serialize<S: Serializer>(
        token: &SessionToken,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&token.to_hex())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SessionToken, D::Error> {
        let raw = String::deserialize(deserializer)?;
        SessionToken::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

impl Ticket {
    /// The single string an operator carries between machines.
    pub fn encode(&self) -> Result<String, SessionError> {
        let json =
            serde_json::to_vec(self).map_err(|error| SessionError::Ticket(error.to_string()))?;
        if json.len() > MAX_TICKET_CHARS / 2 {
            return Err(SessionError::Ticket(
                "ticket exceeds the length limit".into(),
            ));
        }
        Ok(hex::encode(json))
    }

    /// The inverse. Tolerates the whitespace a terminal paste adds.
    pub fn decode(encoded: &str) -> Result<Self, SessionError> {
        let encoded = encoded.trim();
        if encoded.len() > MAX_TICKET_CHARS {
            return Err(SessionError::Ticket(
                "ticket exceeds the length limit".into(),
            ));
        }
        let raw = hex::decode(encoded)
            .map_err(|_| SessionError::Ticket("ticket is not a DARCBench ticket".to_string()))?;
        serde_json::from_slice(&raw)
            .map_err(|_| SessionError::Ticket("ticket is unreadable".into()))
    }

    fn validate(&self) -> Result<(), SessionError> {
        let ip = self.origin.ip().to_canonical();
        if self.origin.ip() != self.control.ip()
            || self.origin.port() == 0
            || self.control.port() == 0
            || self.origin == self.control
            || ip.is_multicast()
            || ip.is_unspecified()
            || matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
        {
            return Err(SessionError::Ticket(
                "expected two distinct ports on one unicast IP".into(),
            ));
        }
        if self
            .offer
            .session_id
            .parse::<darcbench_protocol::RunId>()
            .is_err()
            || self.offer.expires_in_ms > MAX_SESSION_SECS * 1000
            || self.offer.max_duration_ms > self.offer.expires_in_ms
            || self.offer.max_workers > MAX_OFFERED_WORKERS
            || self.offer.max_rate_per_s > MAX_OFFERED_RATE_PER_S
            || self.offer.object_sizes.is_empty()
            || self
                .offer
                .object_sizes
                .iter()
                .any(|&bytes| !DRIVE_SHAPES.iter().any(|shape| shape.bytes as u64 == bytes))
        {
            return Err(SessionError::Ticket(
                "session offer outside the supported limits".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn tls_config(&self) -> Result<Option<Arc<rustls::ClientConfig>>, SessionError> {
        self.offer
            .certificate_der
            .as_ref()
            .map(|value| {
                crate::web_origin::check_tls_clock(std::time::SystemTime::now())
                    .map_err(|e| SessionError::Ticket(e.to_string()))?;
                let certificate = hex::decode(value)
                    .map_err(|_| SessionError::Ticket("invalid certificate encoding".into()))?;
                web_static::tls_config(rustls_pki_types::CertificateDer::from(certificate))
                    .map_err(|_| SessionError::Ticket("invalid target certificate".into()))
            })
            .transpose()
    }
}

/// A ticket never prints its contents, because one of them is the token.
impl std::fmt::Display for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ticket(origin {}, <secret>)", self.origin)
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("{0}")]
    Ticket(String),
    #[error("could not start the benchmark origin: {0}")]
    Origin(#[from] OriginError),
    #[error("could not start the session control listener: {0}")]
    Control(#[source] std::io::Error),
    #[error("the session length must be between {MIN_SESSION_SECS} and {MAX_SESSION_SECS} seconds, not {0}")]
    SessionLength(u64),
    #[error("the generator refused to load this peer: {0}")]
    Refused(#[from] Refusal),
    #[error("the target refused the report: {0}")]
    Rejected(#[from] ReportRejected),
    #[error("could not reach the target's control listener: {0}")]
    Transport(String),
    #[error("the session expired before the run finished")]
    Expired,
    #[error("the generator could not measure process CPU time required by the session report")]
    ProcessClock,
}

// ---------------------------------------------------------------------------
// The target
// ---------------------------------------------------------------------------

/// What a completed session produced, on the target.
#[derive(Debug, Clone)]
pub struct SessionResult {
    pub report: SessionReport,
    /// The origin's transport is part of the experiment and is known locally.
    pub tls: bool,
    /// The origin's own count, which the report was reconciled against.
    pub served: u64,
    /// Bytes reserved for response bodies, including incomplete writes.
    pub reserved_body_bytes: u64,
    /// Requests that reached the origin without the token.
    ///
    /// Never zero-checked, never fatal, always reported. A non-zero count means
    /// the port was found by something that was not the generator, which an
    /// operator should know even though it did not change the numbers.
    pub refused: u64,
}

/// The machine being measured: an origin, a control listener, and a ticket.
///
/// `Debug` is written out rather than derived. Deriving would be safe today -
/// [`SessionToken`] redacts itself - but it would make the safety of printing a
/// session depend on a field of a field several types away, and that is exactly
/// the kind of property that stops holding when somebody adds a field.
pub struct TargetSession {
    origin: Arc<Origin>,
    control_address: SocketAddr,
    ticket: Ticket,
    deadline: Instant,
    inbox: Arc<OnceLock<SessionReport>>,
    stop: Arc<AtomicBool>,
    /// Shares the control thread's socket, so [`Drop`] can shut it down.
    listener: TcpListener,
    control: Option<std::thread::JoinHandle<()>>,
}

impl TargetSession {
    /// Starts the origin and the control listener on `ip`, and mints a ticket.
    ///
    /// Both listeners take an OS-assigned port. Neither is configurable, for
    /// the reason [`Origin::start`] gives: a benchmark that races whatever the
    /// operator already has listening is a benchmark that damages the machine
    /// it was asked to measure.
    pub fn start(
        ip: IpAddr,
        object_sizes: Vec<usize>,
        tls: bool,
        ttl: Duration,
    ) -> Result<Self, SessionError> {
        let seconds = ttl.as_secs();
        if ttl < Duration::from_secs(MIN_SESSION_SECS)
            || ttl > Duration::from_secs(MAX_SESSION_SECS)
        {
            return Err(SessionError::SessionLength(seconds));
        }

        let token = SessionToken::try_new()
            .map_err(|error| SessionError::Ticket(format!("no entropy for a token: {error}")))?;
        let session_id = darcbench_protocol::RunId::try_new()
            .map_err(|error| SessionError::Ticket(format!("no entropy for a session id: {error}")))?
            .as_str()
            .to_string();

        let origin = Arc::new(Origin::start(OriginConfig {
            object_sizes: object_sizes.clone(),
            tls,
            bind: Bind::External(ip),
            token: Some(object_token(&token)?),
        })?);

        // Bound before the ticket is minted, so the ticket cannot name a port
        // nothing is listening on.
        let listener = TcpListener::bind(SocketAddr::new(ip, 0)).map_err(SessionError::Control)?;
        let control_address = listener.local_addr().map_err(SessionError::Control)?;
        let accepting = listener.try_clone().map_err(SessionError::Control)?;

        let offer = SessionOffer {
            protocol: EXTERNAL_PROTOCOL_VERSION.to_string(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            session_id,
            object_sizes: object_sizes.iter().map(|&size| size as u64).collect(),
            tls,
            certificate_der: origin
                .certificate_der()
                .map(|der| hex::encode(der.as_ref())),
            expires_in_ms: ttl.as_millis().min(u128::from(u64::MAX)) as u64,
            max_duration_ms: ttl.as_millis().min(u128::from(u64::MAX)) as u64,
            max_rate_per_s: MAX_OFFERED_RATE_PER_S,
            max_workers: MAX_OFFERED_WORKERS,
        };

        let ticket = Ticket {
            origin: origin.address(),
            control: control_address,
            token,
            offer,
        };

        ticket.validate()?;
        let deadline = Instant::now() + ttl;
        if !origin.install_consent(Consent::new(&ticket, deadline)?) {
            return Err(SessionError::Ticket(
                "could not bind the session to its origin".into(),
            ));
        }
        let token = report_token(&ticket.token)?;

        let inbox = Arc::new(OnceLock::new());
        let stop = Arc::new(AtomicBool::new(false));
        let control = {
            let inbox = Arc::clone(&inbox);
            let stop = Arc::clone(&stop);
            let tls = origin.tls_config();
            std::thread::Builder::new()
                .name("darcbench-session-control".to_string())
                .spawn(move || {
                    control_loop(accepting, token, inbox, stop, tls, deadline, CONTROL_TIMES)
                })
                .map_err(SessionError::Control)?
        };

        Ok(Self {
            origin,
            control_address,
            ticket,
            deadline,
            inbox,
            stop,
            listener,
            control: Some(control),
        })
    }

    pub fn ticket(&self) -> &Ticket {
        &self.ticket
    }

    pub fn origin_address(&self) -> SocketAddr {
        self.origin.address()
    }

    pub fn control_address(&self) -> SocketAddr {
        self.control_address
    }

    /// Requests the origin has answered so far.
    pub fn served(&self) -> u64 {
        self.origin.served()
    }

    /// Requests that reached the origin without the session token.
    pub fn refused(&self) -> u64 {
        self.origin.refused()
    }

    /// Blocks until a report arrives and reconciles, or the session expires.
    ///
    /// `poll` is how often the deadline is checked. It bounds how long after
    /// expiry this returns, and nothing else: a report that arrives is picked
    /// up on the next tick.
    pub fn wait(&self, poll: Duration) -> Result<SessionResult, SessionError> {
        loop {
            if let Some(report) = self.inbox.get().cloned() {
                // Read after the report is in hand. The origin's counter is
                // monotonic, so reading it later can only ever include *more*
                // requests - which fails the reconciliation in the safe
                // direction, toward "somebody else was here", rather than
                // toward accepting a claim the origin cannot support.
                let served = self.origin.served();
                report.reconcile(&self.ticket.offer.session_id, served)?;
                let reserved_body_bytes = self.origin.reserved_bytes();
                validate_report(&report, &self.ticket.offer, reserved_body_bytes)?;
                return Ok(SessionResult {
                    report,
                    tls: self.ticket.offer.tls,
                    served,
                    reserved_body_bytes,
                    refused: self.origin.refused(),
                });
            }
            if Instant::now() >= self.deadline {
                return Err(SessionError::Expired);
            }
            std::thread::sleep(poll.min(Duration::from_secs(1)));
        }
    }
}

impl Drop for TargetSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept, exactly as the origin does.
        if !stop_listening(&self.listener) {
            return;
        }
        if let Some(control) = self.control.take() {
            let _ = control.join();
        }
    }
}

/// Highest rate a target will let a generator ask for.
///
/// Not a capability claim - no machine serves five million requests a second -
/// but a bound on what a generator may *schedule*. It exists so a mistyped
/// rate becomes a clamp with a note in the bundle rather than a generator
/// allocating a schedule it can never execute.
const MAX_OFFERED_RATE_PER_S: f64 = 5_000_000.0;

/// Highest connection count a target will let a generator open.
///
/// Each one is a thread on the generator and a connection slot on the origin,
/// and the origin's own ceiling is 512. Well below it, because a generator
/// that opens every slot leaves none for the shape that measures connection
/// setup.
const MAX_OFFERED_WORKERS: u32 = 256;

// ---------------------------------------------------------------------------
// The control listener
// ---------------------------------------------------------------------------

fn control_loop(
    listener: TcpListener,
    token: SessionToken,
    inbox: Arc<OnceLock<SessionReport>>,
    stop: Arc<AtomicBool>,
    tls: Option<Arc<rustls::ServerConfig>>,
    deadline: Instant,
    times: ControlTimes,
) {
    loop {
        let accepted = listener.accept();
        if stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return;
        }
        let Ok((stream, _peer)) = accepted else {
            // A peer that reset while queued, or no free descriptor. The
            // report of a finished run may still be on its way.
            std::thread::sleep(ACCEPT_PAUSE);
            continue;
        };
        // Serially, on this thread. One report per session means concurrency
        // here would buy nothing and would add a way for a peer to occupy
        // several threads by opening several connections and going quiet.
        let started = Instant::now();
        let end = deadline.min(started + times.report);
        let head_end = deadline.min(started + times.head);
        let Ok(stream) = Socket::new(stream, times.report, Some(head_end)) else {
            continue;
        };
        match &tls {
            None => {
                let mut stream = stream;
                serve_control(&mut stream, &token, &inbox, |stream| {
                    stream.set_deadline(end);
                });
            }
            Some(config) => {
                match rustls::ServerConnection::new(Arc::clone(config)) {
                    Ok(connection) => {
                        let mut stream = rustls::StreamOwned::new(connection, stream);
                        serve_control(&mut stream, &token, &inbox, |stream| {
                            stream.sock.set_deadline(end);
                        });
                    }
                    // A handshake this end could not even set up. Nothing to
                    // say to the peer that it could read.
                    Err(_) => continue,
                }
            }
        }
    }
}

/// Reads one request, answers it, and closes. Never keep-alive.
///
/// One report per session, so a connection that has been answered has nothing
/// left to do, and closing is one fewer thing to bound.
fn serve_control<S: Read + Write>(
    stream: &mut S,
    token: &SessionToken,
    inbox: &OnceLock<SessionReport>,
    extend: impl FnOnce(&mut S),
) {
    let request = read_control_request(stream, |stream, presented| {
        if token.matches(presented) {
            extend(stream);
        }
    });
    let (status, body) = match request {
        Err(status) => (status, String::new()),
        Ok(request) => handle_control_request(&request, token, inbox),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

struct ControlRequest {
    post: bool,
    path: String,
    token: Option<SessionToken>,
    body: Vec<u8>,
}

/// Reads a complete request, or the status to answer with instead.
///
/// `presented` runs between the head and the body, with the token if there is
/// one. A body without a valid token is still read, because closing on unread
/// bytes resets the connection and the peer would lose the answer.
fn read_control_request<S: Read>(
    stream: &mut S,
    presented: impl FnOnce(&mut S, &SessionToken),
) -> Result<ControlRequest, &'static str> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    // The head.
    let head_end = loop {
        if let Some(index) = find_double_crlf(&buffer) {
            break index;
        }
        if buffer.len() >= MAX_CONTROL_BYTES {
            return Err("431 Request Header Fields Too Large");
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return Err("400 Bad Request"),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    };

    // Copied out of `buffer` rather than borrowed from it: the body is drained
    // from the same buffer below, and a parser that borrowed the head would
    // make that a borrow-checker argument instead of a straight read.
    let head = String::from_utf8(buffer[..head_end].to_vec()).map_err(|_| "400 Bad Request")?;
    let mut lines = head.split("\r\n");
    let mut fields = lines.next().ok_or("400 Bad Request")?.split(' ');
    let method = fields.next().ok_or("400 Bad Request")?;
    let path = fields.next().ok_or("400 Bad Request")?.to_string();

    if fields.next() != Some("HTTP/1.1") || fields.next().is_some() {
        return Err("400 Bad Request");
    }
    let mut token = None;
    let mut length = None;
    for line in lines {
        // Continuation lines are refused rather than interpreted, for the same
        // reason the origin refuses them: the only reason to send one is to
        // find out what this parser does with it.
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err("400 Bad Request");
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err("400 Bad Request");
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() || !value.bytes().all(|c| c.is_ascii_digit()) {
                return Err("400 Bad Request");
            }
            length = Some(value.parse::<usize>().map_err(|_| "400 Bad Request")?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            // No chunked decoding here. A body this listener cannot measure in
            // advance is a body it cannot bound.
            return Err("400 Bad Request");
        } else if name.eq_ignore_ascii_case(TOKEN_HEADER) {
            if token.is_some() {
                return Err("400 Bad Request");
            }
            token = Some(value.parse().map_err(|_| "401 Unauthorized")?);
        }
    }

    // Checked against the bound *before* reading, so an oversized
    // `Content-Length` is refused rather than read.
    let length = length.unwrap_or(0);
    if length > MAX_CONTROL_BYTES.saturating_sub(head_end + 4) || head_end + 4 > MAX_CONTROL_BYTES {
        return Err("413 Payload Too Large");
    }

    if let Some(token) = &token {
        presented(stream, token);
    }

    let mut body: Vec<u8> = buffer.drain(head_end + 4..).collect();
    if body.len() > length {
        return Err("400 Bad Request");
    }
    while body.len() < length {
        let remaining = (length - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..remaining]) {
            Ok(0) | Err(_) => return Err("400 Bad Request"),
            Ok(read) => body.extend_from_slice(&chunk[..read]),
        }
    }

    Ok(ControlRequest {
        post: method == "POST",
        path,
        token,
        body,
    })
}

fn handle_control_request(
    request: &ControlRequest,
    token: &SessionToken,
    inbox: &OnceLock<SessionReport>,
) -> (&'static str, String) {
    // Before the path, so an unauthenticated peer cannot distinguish a live
    // session's control listener from any other socket by which paths exist.
    let authorised = request
        .token
        .as_ref()
        .is_some_and(|presented| token.matches(presented));
    if !authorised {
        return ("401 Unauthorized", json_error("unauthorized"));
    }
    if !request.post || request.path != REPORT_PATH {
        return ("404 Not Found", json_error("no such endpoint"));
    }

    let report: SessionReport = match serde_json::from_slice(&request.body) {
        Ok(report) => report,
        Err(_) => return ("400 Bad Request", json_error("invalid report")),
    };

    // The generator sends the same report again when it lost the answer to the
    // first attempt. Only a different one is a conflict.
    if inbox
        .set(report)
        .is_err_and(|again| inbox.get() != Some(&again))
    {
        return (
            "409 Conflict",
            json_error("this session already has a report"),
        );
    }
    ("202 Accepted", "{\"accepted\":true}".to_string())
}

fn json_error(message: &str) -> String {
    // Built with serde rather than by formatting, so a message containing a
    // quote produces valid JSON instead of a document the peer cannot parse.
    serde_json::json!({ "error": message }).to_string()
}

fn find_double_crlf(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

// ---------------------------------------------------------------------------
// The generator
// ---------------------------------------------------------------------------

/// One shape the driver will measure. Mirrors `web.static`'s table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveShape {
    pub key: &'static str,
    pub bytes: usize,
    pub reuse: Reuse,
}

/// The machine producing the load.
///
/// `Debug` written out for the same reason as [`TargetSession`]'s.
pub struct Driver {
    ticket: Ticket,
    accepted: AcceptedSession,
    deadline: Instant,
    phases: u32,
    reserved: u64,
}

impl Driver {
    /// Validate a ticket before opening a socket. Then authenticate the
    /// advertised origin and use its current lifetime to grant the plan.
    pub fn open(ticket: Ticket, wanted: LoadRequest) -> Result<Self, SessionError> {
        ticket.offer.accept(wanted)?;
        ticket.validate()?;
        if wanted.phases as usize > DRIVE_SHAPES.len() {
            return Err(Refusal::ImplausibleRequest {
                detail: "more phases than supported shapes".into(),
            }
            .into());
        }
        let deadline = session_consent::confirm(&ticket)?;
        let mut live = ticket.offer.clone();
        live.expires_in_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        let accepted = live.accept(wanted)?;
        Ok(Self {
            ticket,
            accepted,
            deadline,
            phases: 0,
            reserved: 0,
        })
    }

    pub fn accepted(&self) -> &AcceptedSession {
        &self.accepted
    }

    fn plan(&self) -> LoadPlan {
        let grant = self.accepted.granted;
        LoadPlan {
            rate_per_s: grant.rate_per_s,
            duration: Duration::from_millis(grant.duration_ms),
            workers: grant.workers as usize,
            warmup: u64::from(grant.workers),
        }
    }

    /// Preflight a complete sequence before sending its first object request.
    /// Individual calls to measure also charge the cumulative limit.
    pub fn planned_body_bytes(&self, shapes: &[DriveShape]) -> Result<u64, SessionError> {
        if shapes.is_empty() || shapes.len() > (self.accepted.granted.phases - self.phases) as usize
        {
            return Err(Refusal::ImplausibleRequest {
                detail: "phase count exceeds the remaining session grant".into(),
            }
            .into());
        }
        let plan = self.plan();
        let requests = plan.scheduled().saturating_add(plan.warmup);
        let mut bytes = 0u64;
        for shape in shapes {
            if !DRIVE_SHAPES.contains(shape)
                || !self.accepted.object_sizes.contains(&(shape.bytes as u64))
            {
                return Err(SessionError::Transport(format!(
                    "the target does not serve the requested {}-byte shape",
                    shape.bytes
                )));
            }
            bytes = bytes.saturating_add(requests.saturating_mul(shape.bytes as u64));
        }
        if self.reserved.saturating_add(bytes) > MAX_EXTERNAL_BODY_BYTES {
            return Err(Refusal::ImplausibleRequest {
                detail: format!(
                    "the plan requests {bytes} body bytes, with {} left. Lower the rate, duration or connections, or select a smaller shape",
                    MAX_EXTERNAL_BODY_BYTES - self.reserved
                ),
            }.into());
        }
        Ok(bytes)
    }

    /// Require a fresh proof on the object listener for every phase, even
    /// if the caller kept the driver idle for a long time after opening it.
    pub fn measure(&mut self, shape: DriveShape) -> Result<ShapeReport, SessionError> {
        let bytes = self.planned_body_bytes(&[shape])?;
        // The external protocol requires a numeric CPU percentage. Avoid
        // sending requests if the local process clock cannot supply it.
        loadgen::process_cpu_time().ok_or(SessionError::ProcessClock)?;
        let plan = self.plan();
        let deadline = self.deadline.min(session_consent::confirm(&self.ticket)?);
        if deadline.saturating_duration_since(Instant::now()) < plan.duration {
            return Err(SessionError::Expired);
        }
        let client = web_static::HttpClient::new(
            self.ticket.origin,
            format!("/o/{}", shape.bytes),
            shape.bytes,
            shape.reuse,
            self.ticket.tls_config()?,
            plan.workers,
        )
        .with_session_token(object_token(&self.ticket.token)?.to_hex())
        .with_session_deadline(deadline);

        self.phases += 1;
        self.reserved += bytes;
        let outcome = loadgen::run_until(&client, &plan, Some(deadline))
            .map_err(|error| SessionError::Transport(error.to_string()))?;
        if Instant::now() >= deadline {
            return Err(SessionError::Expired);
        }
        shape_report(shape, &plan, &outcome)
    }

    /// Posts a finished report and returns once the target has accepted it.
    pub fn submit(&self, shapes: Vec<ShapeReport>) -> Result<(), SessionError> {
        let report = SessionReport {
            protocol: EXTERNAL_PROTOCOL_VERSION.to_string(),
            session_id: self.accepted.session_id.clone(),
            generator: identity(),
            shapes,
            clamps: self.accepted.clamps.clone(),
        };
        let body = serde_json::to_vec(&report)
            .map_err(|error| SessionError::Transport(error.to_string()))?;
        post_report(&self.ticket, &body, self.deadline)
    }
}

fn identity() -> GeneratorIdentity {
    GeneratorIdentity {
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpus: std::thread::available_parallelism()
            .map(|count| count.get() as u32)
            .unwrap_or(0),
    }
}

fn shape_report(
    shape: DriveShape,
    plan: &LoadPlan,
    outcome: &LoadOutcome,
) -> Result<ShapeReport, SessionError> {
    Ok(ShapeReport {
        shape: shape.key.to_string(),
        object_bytes: shape.bytes as u64,
        requests_scheduled: outcome.scheduled,
        requests_completed: outcome.completed,
        requests_failed: outcome.errors,
        // The count the generator *achieved*, never the count it planned.
        // `successful_requests` puts this on the strict upper bound against
        // what the origin served, so claiming a warm-up the origin never
        // answered - one refused connection is enough - rejects an otherwise
        // valid run and blames a third party who was never there.
        requests_warmup: outcome.warmup_completed,
        workers: plan.workers as u32,
        duration_ms: plan.duration.as_millis() as u64,
        elapsed_ms: outcome.elapsed.as_secs_f64() * 1000.0,
        error_examples: outcome.error_examples.clone(),
        bytes: outcome.bytes,
        offered_rate_per_s: plan.rate_per_s,
        achieved_rate_per_s: outcome.achieved_rate_per_s,
        service_ms: summarise(&outcome.service_ms),
        response_ms: summarise(&outcome.response_ms),
        saturation: outcome
            .warning(None)
            .map(|warning| warning.message)
            .filter(|_| outcome.saturation.is_saturated()),
        generator_cpu_pct: outcome
            .process_cpu_pct()
            .ok_or(SessionError::ProcessClock)?,
    })
}

/// Independent consistency check on the receiving host. This catches a
/// report that changes the object size or inflates a rate without inventing
/// a matching duration. Only the origin can attest to its body reservations.
fn validate_report(
    report: &SessionReport,
    offer: &SessionOffer,
    reserved: u64,
) -> Result<(), ReportRejected> {
    use ReportRejected::InconsistentWork;
    if report.shapes.len() > DRIVE_SHAPES.len()
        || report
            .clamps
            .iter()
            .any(|note| note.chars().any(char::is_control))
    {
        return Err(InconsistentWork);
    }
    let mut attempted = 0u64;
    let mut received = 0u64;
    let mut elapsed = 0.0;
    for (index, shape) in report.shapes.iter().enumerate() {
        let matches_shape = DRIVE_SHAPES
            .iter()
            .any(|known| known.key == shape.shape && known.bytes as u64 == shape.object_bytes);
        if !matches_shape
            || !offer.object_sizes.contains(&shape.object_bytes)
            || report.shapes[..index]
                .iter()
                .any(|prior| prior.shape == shape.shape)
            || !(1..=offer.max_workers).contains(&shape.workers)
            || !(1.0..=offer.max_rate_per_s).contains(&shape.offered_rate_per_s)
            || !(darcbench_protocol::external::MIN_PHASE_MS..=offer.max_duration_ms)
                .contains(&shape.duration_ms)
            || !shape.elapsed_ms.is_finite()
            || shape.elapsed_ms + 1e-6 < shape.duration_ms as f64
            || !shape.generator_cpu_pct.is_finite()
            || shape.generator_cpu_pct < 0.0
            || shape.requests_warmup > u64::from(shape.workers)
            || shape
                .error_examples
                .iter()
                .chain(shape.saturation.iter())
                .any(|text| text.chars().any(char::is_control))
        {
            return Err(InconsistentWork);
        }
        elapsed += shape.elapsed_ms;
        let plan = LoadPlan {
            rate_per_s: shape.offered_rate_per_s,
            duration: Duration::from_millis(shape.duration_ms),
            workers: shape.workers as usize,
            warmup: u64::from(shape.workers),
        };
        let scheduled = plan.scheduled();
        let completed = shape.requests_completed;
        let rate = completed as f64 * 1000.0 / shape.elapsed_ms;
        if scheduled != shape.requests_scheduled
            || completed.checked_add(shape.requests_failed) != Some(scheduled)
            || completed.checked_mul(shape.object_bytes) != Some(shape.bytes)
            || !shape.achieved_rate_per_s.is_finite()
            || (rate - shape.achieved_rate_per_s).abs() > 1e-9 * rate.max(1.0)
            || !valid_summary(&shape.service_ms, completed)
            || !valid_summary(&shape.response_ms, completed)
            || shape.response_ms.mean_ms + 1e-9 < shape.service_ms.mean_ms
        {
            return Err(InconsistentWork);
        }
        attempted = attempted.saturating_add(
            scheduled
                .saturating_add(plan.warmup)
                .saturating_mul(shape.object_bytes),
        );
        received = received
            .saturating_add(shape.bytes)
            .saturating_add(shape.requests_warmup.saturating_mul(shape.object_bytes));
    }
    if attempted > MAX_EXTERNAL_BODY_BYTES
        || received > reserved
        || elapsed > offer.expires_in_ms as f64
    {
        return Err(InconsistentWork);
    }
    Ok(())
}

fn valid_summary(summary: &LatencySummary, count: u64) -> bool {
    if count == 0 {
        return summary == &LatencySummary::default();
    }
    let values = [
        summary.p50_ms,
        summary.p90_ms,
        summary.p99_ms,
        summary.max_ms,
    ];
    summary.count == count
        && values.iter().all(|x| x.is_finite() && *x >= 0.0)
        && values.is_sorted()
        && (0.0..=summary.max_ms + 1e-9).contains(&summary.mean_ms)
}

/// Reduces a sample series to what a metric needs.
///
/// Sorts a copy rather than the caller's data: the outcome is the run's
/// evidence and reordering it in place would silently destroy the arrival
/// order anything else might want to read.
fn summarise(samples: &[f64]) -> LatencySummary {
    if samples.is_empty() {
        return LatencySummary::default();
    }
    let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return LatencySummary::default();
    }
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let count = sorted.len();
    let at = |percent: f64| -> f64 {
        // Nearest-rank, clamped. The index is bounded rather than trusted to
        // land in range, because a percentile of 100 on a one-element series
        // would otherwise index past the end.
        let rank = ((percent as usize) * count).div_ceil(100);
        sorted[rank.saturating_sub(1).min(count - 1)]
    };
    LatencySummary {
        count: count as u64,
        mean_ms: sorted.iter().sum::<f64>() / count as f64,
        p50_ms: at(50.0),
        p90_ms: at(90.0),
        p99_ms: at(99.0),
        max_ms: sorted[count - 1],
    }
}

/// Sends the report over the same transport the origin uses.
///
/// The run is over by now and cannot be repeated inside the session, so a
/// connection that breaks is tried again until the session ends. Every attempt
/// sends the same bytes, and any answer from the target is final.
fn post_report(ticket: &Ticket, body: &[u8], deadline: Instant) -> Result<(), SessionError> {
    let tls = ticket.tls_config()?;
    let request = format!(
        "POST {REPORT_PATH} HTTP/1.1\r\nHost: {}\r\n{TOKEN_HEADER}: {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        ticket.control,
        report_token(&ticket.token)?.to_hex(),
        body.len()
    );
    if request.len().saturating_add(body.len()) > MAX_CONTROL_BYTES {
        return Err(SessionError::Transport(
            "report exceeds the control limit".into(),
        ));
    }
    let status = loop {
        let end = deadline.min(Instant::now() + REPORT_TIMEOUT);
        let error =
            match Connection::connect(ticket.control, tls.as_ref(), REPORT_TIMEOUT, Some(end)) {
                Ok(mut stream) => match exchange(&mut stream, request.as_bytes(), body) {
                    Ok(status) => break status,
                    Err(error) => error,
                },
                Err(error) => {
                    let closed = error.kind() == std::io::ErrorKind::ConnectionRefused;
                    let error = SessionError::Transport(format!("connect: {error}"));
                    // Nothing listens there any more, so the session is over.
                    if closed {
                        return Err(error);
                    }
                    error
                }
            };
        if deadline.saturating_duration_since(Instant::now()) <= RETRY_PAUSE {
            return Err(error);
        }
        std::thread::sleep(RETRY_PAUSE);
    };

    match status {
        202 => Ok(()),
        401 => Err(SessionError::Transport(
            "the target refused the session token".to_string(),
        )),
        409 => Err(SessionError::Transport(
            "the target already has a report for this session".to_string(),
        )),
        other => Err(SessionError::Transport(format!(
            "the target answered {other} to the report"
        ))),
    }
}

/// Writes a request and reads back the status code.
fn exchange<S: Read + Write>(
    stream: &mut S,
    head: &[u8],
    body: &[u8],
) -> Result<u16, SessionError> {
    stream
        .write_all(head)
        .and_then(|()| stream.write_all(body))
        .and_then(|()| stream.flush())
        .map_err(|error| SessionError::Transport(format!("write: {error}")))?;

    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buffer.iter().position(|&byte| byte == b'\r') {
            let line = std::str::from_utf8(&buffer[..end])
                .map_err(|_| SessionError::Transport("unreadable status line".to_string()))?;
            return line
                .split(' ')
                .nth(1)
                .and_then(|code| code.parse().ok())
                .ok_or_else(|| SessionError::Transport(format!("unreadable status: {line}")));
        }
        if buffer.len() > 1024 {
            return Err(SessionError::Transport(
                "the peer did not send an HTTP status line".to_string(),
            ));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(SessionError::Transport(
                    "the target closed without answering".to_string(),
                ))
            }
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) => return Err(SessionError::Transport(format!("read: {error}"))),
        }
    }
}

/// Four shapes share the transport selected by the operator.
pub const DRIVE_SHAPES: &[DriveShape] = &[
    DriveShape {
        key: "requests.small_keepalive",
        bytes: 1024,
        reuse: Reuse::KeepAlive,
    },
    DriveShape {
        // Not `connections.plaintext`, which is what `web.static` calls its
        // in-process equivalent. A session has one origin and it is either
        // plaintext or TLS for all of it, so naming the transport in the shape
        // would have labelled a TLS measurement "plaintext" whenever the
        // operator passed --tls. The transport is recorded once, on the
        // session, where it is true.
        key: "connections.per_request",
        bytes: 1024,
        reuse: Reuse::PerRequest,
    },
    DriveShape {
        key: "throughput.medium",
        bytes: 64 * 1024,
        reuse: Reuse::KeepAlive,
    },
    DriveShape {
        key: "throughput.large",
        bytes: 1024 * 1024,
        reuse: Reuse::KeepAlive,
    },
];

impl std::fmt::Debug for TargetSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetSession")
            .field("origin", &self.origin.address())
            .field("control", &self.control_address)
            .field("session", &self.ticket.offer.session_id)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver")
            .field("origin", &self.ticket.origin)
            .field("session", &self.accepted.session_id)
            .field("granted", &self.accepted.granted)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpStream};

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const KIB: usize = 1024;

    fn target(tls: bool) -> TargetSession {
        TargetSession::start(
            LOOPBACK,
            vec![KIB],
            tls,
            Duration::from_secs(MIN_SESSION_SECS),
        )
        .unwrap()
    }

    /// A modest plan. The point of these tests is the protocol, not the
    /// machine, so every one of them asks for load two orders of magnitude
    /// below what a loopback origin serves - a test that flakes under load
    /// tells you nothing about the thing it was written for.
    fn modest() -> LoadRequest {
        LoadRequest {
            rate_per_s: 200.0,
            duration_ms: 1000,
            workers: 4,
            phases: 1,
        }
    }

    #[test]
    fn a_session_runs_end_to_end_and_reconciles() {
        // The whole feature in one test: mint a ticket, carry it, refuse to
        // proceed without an offer, load the origin, post the report, and have
        // the target check the claim against what it actually served.
        let target = target(false);
        let carried = target.ticket().encode().unwrap();

        let mut driver = Driver::open(Ticket::decode(&carried).unwrap(), modest()).unwrap();
        let shape = DriveShape {
            key: "requests.small_keepalive",
            bytes: KIB,
            reuse: Reuse::KeepAlive,
        };
        let report = driver.measure(shape).unwrap();
        assert!(report.requests_completed > 0, "{report:?}");
        assert!(driver.measure(shape).is_err(), "one grant allows one phase");
        driver.submit(vec![report]).unwrap();

        let result = target.wait(Duration::from_millis(50)).unwrap();
        assert!(!result.tls);
        assert_eq!(result.tls, driver.accepted().tls);
        assert_eq!(result.report.shapes.len(), 1);
        assert!(result.served >= result.report.claimed_requests());
        assert_eq!(result.refused, 0);
        assert_eq!(result.reserved_body_bytes, result.served * KIB as u64);
    }

    #[test]
    fn an_unrelated_loopback_listener_gets_one_challenge_and_no_credentials() {
        let target = target(false);
        let mut ticket = target.ticket().clone();
        let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
        ticket.origin = listener.local_addr().unwrap();
        let secret = ticket.token.to_hex();
        let object = object_token(&ticket.token).unwrap().to_hex();
        let report = report_token(&ticket.token).unwrap().to_hex();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = vec![];
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
                assert!(request.len() < 512);
            }
            // Even a byte-for-byte matching success head is insufficient.
            stream
                .write_all(crate::web_origin::success_head(40, true).as_bytes())
                .unwrap();
            stream.write_all(&[0u8; 40]).unwrap();
            String::from_utf8(request).unwrap()
        });
        let result = Driver::open(ticket, modest());
        assert!(matches!(
            result,
            Err(SessionError::Refused(Refusal::NotATarget { .. }))
        ));
        let request = peer.join().unwrap();
        assert!(request.starts_with("GET /.well-known/darcbench/2/"));
        for private in [&secret, &object, &report] {
            assert!(!request.contains(private));
        }
        assert!(!request.contains(TOKEN_HEADER));
        assert!(!request.contains("/o/"));
        assert_eq!(target.served(), 0);
    }

    #[test]
    fn the_origin_authenticates_the_complete_offer_and_both_ports() {
        let target = target(false);
        let mut changed_control = target.ticket().clone();
        let spare = TcpListener::bind((LOOPBACK, 0)).unwrap();
        changed_control.control = spare.local_addr().unwrap();
        let mut changed_offer = target.ticket().clone();
        changed_offer.offer.max_workers -= 1;
        for ticket in [changed_control, changed_offer] {
            assert!(matches!(
                Driver::open(ticket, modest()),
                Err(SessionError::Refused(Refusal::NotATarget { .. }))
            ));
        }
        assert_eq!(target.refused(), 2);
        assert_eq!(target.served(), 0);
    }

    #[test]
    fn a_local_ticket_check_rejects_implausible_addresses_and_limits() {
        let target = target(false);
        let ticket = target.ticket();
        for port in [0, ticket.origin.port()] {
            let mut bad = ticket.clone();
            bad.control.set_port(port);
            assert!(bad.validate().is_err());
        }
        let mut bad = ticket.clone();
        bad.control.set_ip("127.0.0.2".parse().unwrap());
        assert!(bad.validate().is_err());
        for ip in ["::", "::ffff:0.0.0.0", "255.255.255.255", "224.0.0.1"] {
            let ip = ip.parse().unwrap();
            bad.origin.set_ip(ip);
            bad.control.set_ip(ip);
            assert!(bad.validate().is_err());
        }
        let mut bad = ticket.clone();
        bad.offer.max_workers = u32::MAX;
        assert!(bad.validate().is_err());
        assert!(Ticket::decode(&"a".repeat(MAX_TICKET_CHARS + 1)).is_err());
        assert_eq!(target.refused(), 0);
    }

    #[test]
    fn preflight_charges_warmup_and_all_shapes_before_loading() {
        let target = TargetSession::start(
            LOOPBACK,
            vec![KIB, 64 * KIB, 1024 * KIB],
            false,
            Duration::from_secs(60),
        )
        .unwrap();
        let plan = LoadRequest {
            workers: 32,
            phases: 4,
            rate_per_s: 32.0,
            duration_ms: 10_000,
        };
        let driver = Driver::open(target.ticket().clone(), plan).unwrap();
        assert_eq!(
            driver.planned_body_bytes(DRIVE_SHAPES).unwrap(),
            352 * (2 + 64 + 1024) * 1024
        );
        let excessive = Driver::open(
            target.ticket().clone(),
            LoadRequest {
                rate_per_s: 5000.0,
                ..plan
            },
        )
        .unwrap();
        assert!(excessive.planned_body_bytes(DRIVE_SHAPES).is_err());
        assert!(excessive.planned_body_bytes(&DRIVE_SHAPES[..1]).is_ok());
        let boundary = Driver::open(
            target.ticket().clone(),
            LoadRequest {
                workers: 1,
                rate_per_s: 512.0,
                ..modest()
            },
        )
        .unwrap();
        assert!(boundary.planned_body_bytes(&DRIVE_SHAPES[3..]).is_err());
        assert_eq!(target.served(), 0);
    }

    #[test]
    fn changing_object_sizes_or_timing_after_reconciliation_is_detected() {
        let target = target(false);
        let mut driver = Driver::open(target.ticket().clone(), modest()).unwrap();
        let report = driver.measure(DRIVE_SHAPES[0]).unwrap();
        driver.submit(vec![report]).unwrap();
        let result = target.wait(Duration::from_millis(10)).unwrap();
        let offer = &target.ticket().offer;
        let bytes = result.reserved_body_bytes;
        let valid = result.report;
        assert_eq!(validate_report(&valid, offer, bytes), Ok(()));
        assert!(validate_report(&valid, offer, 0).is_err());
        let mut changed = valid.clone();
        changed.shapes[0].object_bytes *= 64;
        assert!(validate_report(&changed, offer, bytes).is_err());
        let mut changed = valid.clone();
        changed.shapes[0].bytes += 1;
        assert!(validate_report(&changed, offer, bytes).is_err());
        let mut changed = valid.clone();
        changed.shapes[0].achieved_rate_per_s *= 1.1;
        assert!(validate_report(&changed, offer, bytes).is_err());
        let mut changed = valid.clone();
        changed.shapes[0].response_ms.count += 1;
        assert!(validate_report(&changed, offer, bytes).is_err());
        assert!(matches!(
            driver.submit(changed.shapes),
            Err(SessionError::Transport(_))
        ));
    }

    #[test]
    fn control_rejects_duplicate_framing_or_credentials_and_counts_the_whole_request() {
        let token = SessionToken::try_new().unwrap().to_hex();
        for extra in [
            "Content-Length: 0".to_string(),
            format!("{TOKEN_HEADER}: {token}"),
            "Transfer-Encoding: chunked".to_string(),
        ] {
            let request = format!("POST /report HTTP/1.1\r\n{TOKEN_HEADER}: {token}\r\nContent-Length: 0\r\n{extra}\r\n\r\n");
            assert_eq!(
                read_control_request(&mut request.as_bytes(), |_, _| ()).err(),
                Some("400 Bad Request")
            );
        }
        let head = format!("POST /report HTTP/1.1\r\nContent-Length: {MAX_CONTROL_BYTES}\r\n\r\n");
        assert_eq!(
            read_control_request(&mut head.as_bytes(), |_, _| ()).err(),
            Some("413 Payload Too Large")
        );
    }

    #[test]
    fn a_session_runs_end_to_end_over_tls() {
        // The control channel shares the origin's certificate, so a generator
        // that pinned the origin can post its report with the pin it has.
        let target = target(true);
        let mut driver = Driver::open(target.ticket().clone(), modest()).unwrap();
        let report = driver
            .measure(DriveShape {
                key: "requests.small_keepalive",
                bytes: KIB,
                reuse: Reuse::KeepAlive,
            })
            .unwrap();
        assert!(report.requests_completed > 0, "{report:?}");
        driver.submit(vec![report]).unwrap();
        let result = target.wait(Duration::from_millis(50)).unwrap();
        assert!(result.tls);
        assert_eq!(result.tls, driver.accepted().tls);
    }

    #[test]
    fn the_generator_refuses_a_peer_whose_protocol_it_does_not_speak() {
        // The consent property: there is no path from `Driver` to the load
        // generator that does not pass through `SessionOffer::accept`, so a
        // peer that did not produce a recognisable offer is never loaded.
        let target = target(false);
        let mut ticket = target.ticket().clone();
        ticket.offer.protocol = "darcbench.external/99".to_string();
        let error = Driver::open(ticket, modest()).unwrap_err();
        assert!(
            matches!(
                error,
                SessionError::Refused(Refusal::UnsupportedProtocol { .. })
            ),
            "{error}"
        );
        // And the origin served nothing, because there is no path from
        // `Driver::open` to the load generator that skips the refusal.
        assert_eq!(target.served(), 0);
    }

    #[test]
    fn a_report_without_the_token_is_refused_by_the_control_listener() {
        let target = target(false);
        let mut ticket = target.ticket().clone();
        ticket.token = SessionToken::try_new().unwrap();
        assert!(matches!(
            Driver::open(ticket.clone(), modest()),
            Err(SessionError::Refused(Refusal::NotATarget { .. }))
        ));
        let error = post_report(&ticket, b"{}", target.deadline).unwrap_err();
        assert!(
            matches!(&error, SessionError::Transport(message) if message.contains("token")),
            "{error}"
        );
    }

    #[test]
    fn a_session_accepts_one_report_and_not_two() {
        // A second report would either overwrite a reconciled result or race
        // the reconciliation. The same one again is a generator that lost the
        // first answer, and it is told that the report arrived.
        let target = target(false);
        let mut driver = Driver::open(target.ticket().clone(), modest()).unwrap();
        let mut report = driver
            .measure(DriveShape {
                key: "requests.small_keepalive",
                bytes: KIB,
                reuse: Reuse::KeepAlive,
            })
            .unwrap();
        driver.submit(vec![report.clone()]).unwrap();
        driver.submit(vec![report.clone()]).unwrap();
        report.requests_completed += 1;
        let error = driver.submit(vec![report]).unwrap_err();
        assert!(
            matches!(&error, SessionError::Transport(message) if message.contains("already")),
            "{error}"
        );
    }

    fn empty_report(ticket: &Ticket) -> Vec<u8> {
        serde_json::to_vec(&SessionReport {
            protocol: EXTERNAL_PROTOCOL_VERSION.to_string(),
            session_id: ticket.offer.session_id.clone(),
            generator: identity(),
            shapes: Vec::new(),
            clamps: Vec::new(),
        })
        .unwrap()
    }

    /// Runs `drive` against a control listener with short deadlines. Returns
    /// whether a report arrived.
    fn with_short_deadlines(tls: bool, drive: impl FnOnce(&Ticket)) -> bool {
        let target = target(tls);
        let mut ticket = target.ticket().clone();
        let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
        ticket.control = listener.local_addr().unwrap();
        let accepting = listener.try_clone().unwrap();
        let token = report_token(&ticket.token).unwrap();
        let inbox = Arc::new(OnceLock::new());
        let stop = Arc::new(AtomicBool::new(false));
        let control = {
            let (inbox, stop) = (Arc::clone(&inbox), Arc::clone(&stop));
            let (tls, deadline) = (target.origin.tls_config(), target.deadline);
            std::thread::spawn(move || {
                let times = ControlTimes {
                    head: Duration::from_millis(100),
                    report: Duration::from_secs(5),
                };
                control_loop(accepting, token, inbox, stop, tls, deadline, times);
            })
        };
        drive(&ticket);
        stop.store(true, Ordering::SeqCst);
        assert!(stop_listening(&listener));
        control.join().unwrap();
        inbox.get().is_some()
    }

    #[test]
    fn silent_connections_cannot_outlast_a_report() {
        // One peer is served at a time. Each silent connection used to hold
        // the listener for thirty seconds, so two of them were enough to
        // outlast the generator and lose a finished run.
        for tls in [false, true] {
            assert!(with_short_deadlines(tls, |ticket| {
                let _silent: Vec<_> = (0..4)
                    .map(|_| TcpStream::connect(ticket.control).unwrap())
                    .collect();
                let deadline = Instant::now() + Duration::from_secs(3);
                post_report(ticket, &empty_report(ticket), deadline).unwrap();
            }));
        }
    }

    #[test]
    fn only_a_peer_with_the_token_is_given_time_for_its_body() {
        for authorised in [true, false] {
            let accepted = with_short_deadlines(false, |ticket| {
                let token = if authorised {
                    report_token(&ticket.token).unwrap()
                } else {
                    SessionToken::try_new().unwrap()
                };
                let body = empty_report(ticket);
                let mut stream = TcpStream::connect(ticket.control).unwrap();
                let head = format!(
                    "POST {REPORT_PATH} HTTP/1.1\r\n{TOKEN_HEADER}: {}\r\nContent-Length: {}\r\n\r\n",
                    token.to_hex(),
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                // Past the budget for the head, well within the other.
                std::thread::sleep(Duration::from_millis(250));
                let _ = stream.write_all(&body);
                let mut answer = String::new();
                let _ = stream.read_to_string(&mut answer);
                // The stranger is cut off at the first budget, unanswered.
                let expected = if authorised { "HTTP/1.1 202" } else { "" };
                assert_eq!(answer.get(..12).unwrap_or_default(), expected);
            });
            assert_eq!(accepted, authorised);
        }
    }

    #[test]
    fn a_failed_accept_does_not_end_the_control_listener() {
        let target = target(false);
        // Every accept without a queued connection now fails. The first one
        // must return before the mode is noticed.
        target.listener.set_nonblocking(true).unwrap();
        let mut stranger = TcpStream::connect(target.control_address()).unwrap();
        stranger
            .write_all(b"POST /report HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut answer = String::new();
        let _ = stranger.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
        std::thread::sleep(ACCEPT_PAUSE * 3);

        let ticket = target.ticket();
        let deadline = Instant::now() + Duration::from_secs(2);
        post_report(ticket, &empty_report(ticket), deadline).unwrap();
        assert!(target.inbox.get().is_some());
    }

    #[test]
    fn a_report_that_got_no_answer_is_sent_again_unchanged() {
        let target = target(false);
        let mut ticket = target.ticket().clone();
        let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
        ticket.control = listener.local_addr().unwrap();
        let body = empty_report(&ticket);
        let ending = body.clone();
        let peer = std::thread::spawn(move || {
            [None, Some("HTTP/1.1 202 Accepted\r\n\r\n")].map(|answer| {
                let mut stream = listener.accept().unwrap().0;
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.ends_with(&ending) {
                    let read = stream.read(&mut chunk).unwrap();
                    request.extend_from_slice(&chunk[..read]);
                }
                if let Some(answer) = answer {
                    stream.write_all(answer.as_bytes()).unwrap();
                }
                request
            })
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        post_report(&ticket, &body, deadline).unwrap();
        let [first, second] = peer.join().unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn teardown_does_not_need_to_reach_the_control_address() {
        let mut target = target(false);
        target.control_address = SocketAddr::new(LOOPBACK, 1);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(target);
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(2))
            .expect("the control listener never stopped");
    }

    #[test]
    fn a_generator_that_inflates_its_numbers_is_caught_by_the_target() {
        // The anti-fabrication property, exercised against a real origin
        // rather than a hand-built report: the driver measures honestly, the
        // number is then multiplied by a thousand, and the target rejects it
        // because a response the generator read is a response the origin sent.
        let target = target(false);
        let mut driver = Driver::open(target.ticket().clone(), modest()).unwrap();
        let mut report = driver
            .measure(DriveShape {
                key: "requests.small_keepalive",
                bytes: KIB,
                reuse: Reuse::KeepAlive,
            })
            .unwrap();
        report.requests_completed = report.requests_completed.saturating_mul(1000) + 1000;
        driver.submit(vec![report]).unwrap();

        let error = target.wait(Duration::from_millis(50)).unwrap_err();
        assert!(
            matches!(
                error,
                SessionError::Rejected(ReportRejected::ClaimExceedsServed { .. })
            ),
            "{error}"
        );
    }

    #[test]
    fn a_third_party_loading_the_origin_invalidates_the_session() {
        // Not a fabrication - the generator is honest here. The origin served
        // requests the report cannot account for, so the numbers describe this
        // machine serving two clients rather than one.
        let target = target(false);
        let mut driver = Driver::open(target.ticket().clone(), modest()).unwrap();
        let report = driver
            .measure(DriveShape {
                key: "requests.small_keepalive",
                bytes: KIB,
                reuse: Reuse::KeepAlive,
            })
            .unwrap();

        // Someone else, with the token, doing more than the allowance.
        let interloper = web_static::HttpClient::new(
            target.origin_address(),
            "/o/1024".to_string(),
            KIB,
            Reuse::KeepAlive,
            None,
            1,
        )
        .with_session_token(object_token(&target.ticket().token).unwrap().to_hex());
        for _ in 0..(darcbench_protocol::external::RECONCILE_SLACK_REQUESTS + 64) {
            crate::loadgen::LoadTarget::request(&interloper, 0).unwrap();
        }

        driver.submit(vec![report]).unwrap();
        let error = target.wait(Duration::from_millis(50)).unwrap_err();
        assert!(
            matches!(
                error,
                SessionError::Rejected(ReportRejected::UnaccountedLoad { .. })
            ),
            "{error}"
        );
    }

    #[test]
    fn requests_that_never_authenticated_are_disclosed_and_not_fatal() {
        // A port scanner must not be able to invalidate somebody's benchmark,
        // and must not be invisible either.
        let target = target(false);
        let mut driver = Driver::open(target.ticket().clone(), modest()).unwrap();
        let report = driver
            .measure(DriveShape {
                key: "requests.small_keepalive",
                bytes: KIB,
                reuse: Reuse::KeepAlive,
            })
            .unwrap();

        let stranger = web_static::HttpClient::new(
            target.origin_address(),
            "/o/1024".to_string(),
            KIB,
            Reuse::PerRequest,
            None,
            1,
        );
        for _ in 0..2000 {
            let _ = crate::loadgen::LoadTarget::request(&stranger, 0);
        }

        driver.submit(vec![report]).unwrap();
        let result = target.wait(Duration::from_millis(50)).unwrap();
        assert!(result.refused >= 2000, "refused {}", result.refused);
    }

    #[test]
    fn a_ticket_round_trips_and_never_prints_its_secret() {
        let target = target(false);
        let ticket = target.ticket();
        let carried = ticket.encode().unwrap();
        assert!(!carried.contains(' '), "a ticket must survive a paste");

        let back = Ticket::decode(&format!("  {carried}\n")).unwrap();
        assert_eq!(back.origin, ticket.origin);
        assert!(back.token.matches(&ticket.token));

        let rendered = format!("{ticket} {ticket:?}");
        assert!(
            !rendered.contains(&ticket.token.to_hex()[..8]),
            "a ticket printed its token: {rendered}"
        );
    }

    #[test]
    fn a_session_shorter_or_longer_than_the_bounds_is_refused() {
        for seconds in [0, MIN_SESSION_SECS - 1, MAX_SESSION_SECS + 1] {
            let error =
                TargetSession::start(LOOPBACK, vec![KIB], false, Duration::from_secs(seconds))
                    .unwrap_err();
            assert!(
                matches!(error, SessionError::SessionLength(_)),
                "{seconds}s: {error}"
            );
        }
    }

    #[test]
    fn a_driver_refuses_a_size_the_target_never_offered() {
        // Otherwise the run is a phase of 404s, which produce plausible-looking
        // throughput for no work.
        let target = target(false);
        let mut driver = Driver::open(target.ticket().clone(), modest()).unwrap();
        let error = driver
            .measure(DriveShape {
                key: "throughput.large",
                bytes: 1024 * 1024,
                reuse: Reuse::KeepAlive,
            })
            .unwrap_err();
        assert!(
            matches!(&error, SessionError::Transport(message) if message.contains("does not serve")),
            "{error}"
        );
    }

    #[test]
    fn the_control_listener_refuses_a_body_larger_than_its_bound() {
        // Checked against the declared length before a byte of it is read.
        let target = target(false);
        let mut stream = TcpStream::connect(target.control_address()).unwrap();
        let request = format!(
            "POST /report HTTP/1.1\r\nHost: x\r\n{TOKEN_HEADER}: {}\r\n\
             Content-Length: {}\r\n\r\n",
            target.ticket().token.to_hex(),
            MAX_CONTROL_BYTES + 1
        );
        stream.write_all(request.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
    }

    #[test]
    fn the_control_listener_answers_an_unknown_endpoint_identically_to_a_wrong_token() {
        // Not identically in text - the point is that neither reveals whether
        // a session is live here. A peer without the token gets 401 whatever
        // path it asks for, so it cannot enumerate endpoints.
        let target = target(false);
        for path in ["/report", "/session", "/", "/../etc/passwd"] {
            let mut stream = TcpStream::connect(target.control_address()).unwrap();
            let request = format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            stream.flush().unwrap();
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            assert!(answer.starts_with("HTTP/1.1 401"), "{path}: {answer}");
        }
    }

    #[test]
    fn a_percentile_of_a_single_sample_does_not_index_past_the_end() {
        let summary = summarise(&[7.0]);
        assert_eq!(summary.count, 1);
        assert_eq!(summary.p99_ms, 7.0);
        assert_eq!(summary.max_ms, 7.0);
        assert_eq!(summarise(&[]).count, 0);
        // Non-finite samples cannot reach a percentile, because a sort that
        // sees a NaN has no defined order to produce.
        assert_eq!(summarise(&[f64::NAN, f64::INFINITY]).count, 0);
    }

    #[test]
    fn summarising_does_not_reorder_the_runs_evidence() {
        let samples = vec![9.0, 1.0, 5.0];
        let copy = samples.clone();
        let summary = summarise(&samples);
        assert_eq!(samples, copy, "the sample series was sorted in place");
        assert_eq!(summary.p50_ms, 5.0);
    }
}
