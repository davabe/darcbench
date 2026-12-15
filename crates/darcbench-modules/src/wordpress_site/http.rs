//! A fresh loopback connection for each WordPress page. One request deadline
//! covers connection setup, writes and the entire response including EOF.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use super::{PLAUSIBLE_PAGE_BYTES, REQUEST_TIMEOUT};
use crate::module::ModuleReporter;
use crate::request_io::{RequestDeadline, RequestSocket};

const CANCEL_POLL: Duration = Duration::from_millis(20);
pub(super) const MAX_RESPONSE: usize = 4 * 1024 * 1024;

pub(super) struct Response {
    pub status: u16,
    pub body_bytes: usize,
    pub elapsed_ms: f64,
    pub cookies: Vec<String>,
    raw: Vec<u8>,
}

impl Response {
    pub(super) fn body(&self) -> &[u8] {
        &self.raw[self.raw.len() - self.body_bytes..]
    }

    pub(super) fn usable(&self) -> bool {
        self.status == 200 && self.body_bytes >= PLAUSIBLE_PAGE_BYTES
    }
}

pub(super) fn parse_response(raw: &[u8]) -> Option<(u16, usize, Vec<String>)> {
    // The body may be anything at all, so only the head is treated as text.
    // No blank line: the response was truncated, which is not a fast page.
    let at = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let body_len = raw.len().saturating_sub(at + 4);
    if at > 64 * 1024 {
        return None;
    }
    let head = std::str::from_utf8(&raw[..at]).ok()?;

    // The version is whatever the server chose to answer with, which is not
    // always the one that was asked for: Apache answers an HTTP/1.0 request
    // with an HTTP/1.1 status line.
    let status_line = head.lines().next()?;
    let code = status_line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| status_line.strip_prefix("HTTP/1.0 "))?
        .split_whitespace()
        .next()?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let status = code.parse().ok()?;
    if !(100..=599).contains(&status) {
        return None;
    }

    // Even on loopback a peer may close the connection halfway through a page.
    let mut length = None;
    for line in head.lines().skip(1) {
        let (field, value) = line.split_once(':')?;
        if field.is_empty()
            || field
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
        {
            return None;
        }
        if field.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() || !value.trim().bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            length = Some(value.trim().parse::<usize>().ok()?);
        } else if field.eq_ignore_ascii_case("Transfer-Encoding") {
            return None;
        }
    }
    if length.is_some_and(|expected| expected != body_len) {
        return None;
    }

    let cookies = head
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("set-cookie")
                // Only the `name=value` pair; the attributes after the first
                // `;` are the browser's business and this is not one.
                .then(|| {
                    value
                        .trim()
                        .split(';')
                        .next()
                        .unwrap_or_default()
                        .to_string()
                })
        })
        .filter(|pair| pair.contains('='))
        .collect();

    Some((status, body_len, cookies))
}

/// Wait on one nonblocking connection. Retrying connect_timeout after
/// every cancellation poll would create extra work for the server.
fn connect(address: SocketAddr, deadline: RequestDeadline<'_>) -> Option<TcpStream> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use rustix::io::Errno;
    use rustix::net::{self, AddressFamily, SocketFlags, SocketType};
    if !address.ip().is_loopback() {
        return None;
    }
    deadline.remaining().ok()?;
    let family = if address.is_ipv4() {
        AddressFamily::INET
    } else {
        AddressFamily::INET6
    };
    let fd = net::socket_with(
        family,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .ok()?;
    let stream = TcpStream::from(fd);
    match net::connect(&stream, &address) {
        Ok(()) => {}
        Err(Errno::INPROGRESS) => {
            let mut fds = [PollFd::new(&stream, PollFlags::OUT)];
            loop {
                let wait = Timespec::try_from(deadline.remaining().ok()?.min(CANCEL_POLL)).ok()?;
                match poll(&mut fds, Some(&wait)) {
                    Ok(0) | Err(Errno::INTR) => continue,
                    Ok(_) if fds[0].revents().contains(PollFlags::OUT) => break,
                    _ => return None,
                }
            }
            if stream.take_error().ok()?.is_some() {
                return None;
            }
        }
        Err(_) => return None,
    }
    deadline.remaining().ok()?;
    stream.set_nonblocking(false).ok()?;
    Some(stream)
}

pub(super) struct Client<'a> {
    pub address: SocketAddr,
    pub reporter: &'a dyn ModuleReporter,
}

impl Client<'_> {
    pub(super) fn get(&self, path: &str, cookies: &[String]) -> Option<Response> {
        self.request(path, cookies, None, None)
    }

    pub(super) fn capacity_request(&self, deadline: Instant) -> bool {
        self.request("/", &[], None, Some(deadline))
            .is_some_and(|response| response.usable())
    }

    pub(super) fn request(
        &self,
        path: &str,
        cookies: &[String],
        body: Option<&str>,
        phase_end: Option<Instant>,
    ) -> Option<Response> {
        // Include the actual published port to avoid canonical redirects.
        let method = if body.is_some() { "POST" } else { "GET" };
        let mut head = format!(
            "{method} {path} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\nUser-Agent: darcbench\r\n",
            self.address
        );
        if !cookies.is_empty() {
            head.push_str(&format!("Cookie: {}\r\n", cookies.join("; ")));
        }
        if let Some(body) = body {
            head.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        head.push_str("\r\n");

        let started = Instant::now();
        let end = started + REQUEST_TIMEOUT;
        let deadline = RequestDeadline::new(
            self.reporter,
            &Instant::now,
            phase_end.map_or(end, |stop| stop.min(end)),
            REQUEST_TIMEOUT,
            CANCEL_POLL,
        );
        let mut stream = RequestSocket::new(connect(self.address, deadline)?, deadline);
        stream.write_all(head.as_bytes()).ok()?;
        if let Some(body) = body {
            stream.write_all(body.as_bytes()).ok()?;
        }
        stream.flush().ok()?;
        let mut raw = Vec::with_capacity(128 * 1024);
        let mut buf = [0; 16 * 1024];
        loop {
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            if raw.len() + n > MAX_RESPONSE {
                return None;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        let (status, body_bytes, cookies) = parse_response(&raw)?;
        deadline.remaining().ok()?;
        Some(Response {
            status,
            body_bytes,
            elapsed_ms,
            cookies,
            raw,
        })
    }
}
