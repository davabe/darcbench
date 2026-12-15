//! Bounded HTTP/1.x responses from the fixed speed-test API.
//!
//! Only a single identity representation with one matching Content-Length
//! or bare HTTP/1.1 chunked coding can supply a download. Redirects, other
//! status codes and ambiguous framing never contribute rates.

mod chunked;

use std::io::{self, Read};
use std::time::Instant;

use super::{Budget, Phases, RequestDeadline, READ_CHUNK};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid speed-test response")
}

fn charged_read(
    input: &mut impl Read,
    budget: &Budget,
    bytes: &mut [u8],
    deadline: RequestDeadline<'_>,
) -> io::Result<usize> {
    budget.allowed()?;
    deadline.remaining()?;
    let granted = budget.reserve(bytes.len() as u64);
    if granted == 0 {
        return Ok(0);
    }
    let result = input.read(&mut bytes[..granted as usize]);
    let n = result.as_ref().copied().unwrap_or_default();
    budget.refund(granted - n as u64);
    // The caller checks time again before accepting any plaintext. A late
    // status can still stop this run even though it cannot supply a sample.
    match result {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
        other => other,
    }
}

pub(super) fn read_response(
    input: &mut impl Read,
    budget: &Budget,
    wanted: Option<u64>,
    mut phases: Phases,
    started: Instant,
    deadline: RequestDeadline<'_>,
) -> io::Result<Phases> {
    let mut head = vec![0; READ_CHUNK];
    let mut used = 0;
    let mut accepted = false;
    loop {
        let n = charged_read(input, budget, &mut head[used..], deadline)?;
        if n == 0 {
            deadline.remaining()?;
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if used == 0 {
            phases.ttfb_ms = deadline.now().duration_since(started).as_secs_f64() * 1000.0;
        }
        let prev = used;
        used += n;
        if !accepted && head[prev..used].contains(&b'\n') {
            let status = http_status(&head[..used]).ok_or_else(invalid)?;
            if status != 200 {
                budget.refuse(status);
                return Err(invalid());
            }
            accepted = true;
        }
        deadline.remaining()?;
        if accepted && wanted.is_none() {
            return Ok(phases);
        }
        // Only the last three previous bytes can span a new terminator.
        if accepted && header_end(&head[prev.saturating_sub(3)..used]).is_some() {
            return finish_download(
                input,
                budget,
                &mut head,
                used,
                wanted.ok_or_else(invalid)?,
                phases,
                deadline,
            );
        }
        if used == head.len() {
            return Err(invalid());
        }
    }
}

pub(super) fn http_status(response: &[u8]) -> Option<u16> {
    let line_end = response.iter().position(|b| *b == b'\n')?;
    // RFC 9112 allows non-UTF-8 octets in the optional reason phrase.
    // That text must never hide a refusal from the shared request budget.
    let line = response[..line_end].strip_suffix(b"\r")?;
    if line.iter().any(|&b| b.is_ascii_control() && b != b'\t') {
        return None;
    }
    let mut parts = line.split(|&b| b == b' ');
    if !matches!(parts.next()?, b"HTTP/1.0" | b"HTTP/1.1") {
        return None;
    }
    let code = std::str::from_utf8(parts.next()?).ok()?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let status = code.parse().ok()?;
    (100..600).contains(&status).then_some(status)
}

pub(super) fn header_end(response: &[u8]) -> Option<usize> {
    response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
}

pub(super) fn framing(head: &[u8], wanted: u64) -> Option<(usize, bool)> {
    if http_status(head)? != 200 {
        return None;
    }
    let offset = header_end(head)?;
    let headers = std::str::from_utf8(&head[..offset])
        .ok()?
        .strip_suffix("\r\n\r\n")?;
    let mut fields = headers.split("\r\n");
    let http11 = fields.next()?.starts_with("HTTP/1.1 ");
    let mut length = None;
    let mut chunked = false;
    let mut identity = false;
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
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            if !http11 || chunked || !value.eq_ignore_ascii_case("chunked") {
                return None;
            }
            chunked = true;
        } else if key.eq_ignore_ascii_case("content-encoding") {
            if identity || !value.eq_ignore_ascii_case("identity") {
                return None;
            }
            identity = true;
        }
    }
    match (length, chunked) {
        (None, true) => Some((offset, true)),
        (Some(n), false) if n == wanted && (head.len() - offset) as u64 <= wanted => {
            Some((offset, false))
        }
        _ => None,
    }
}

/// Start the clock only after parsing the opening bytes. Every uncounted
/// payload byte still consumes both the expected body and the HTTP budget.
pub(super) fn finish_download(
    input: &mut impl Read,
    budget: &Budget,
    buffer: &mut [u8],
    read: usize,
    wanted: u64,
    mut phases: Phases,
    deadline: RequestDeadline<'_>,
) -> io::Result<Phases> {
    let (offset, chunked) = framing(&buffer[..read], wanted).ok_or_else(invalid)?;
    let mut decoder = chunked.then(|| chunked::Decoder::new(wanted));
    let opening = &buffer[offset..read];
    let before = match &mut decoder {
        Some(c) => c.consume(opening)?,
        None => opening.len() as u64,
    };
    let mut received = before;
    let mut charged = read as u64;
    let start = deadline.now();
    while decoder
        .as_ref()
        .map_or(received < wanted, |d| !d.complete())
    {
        // The same 64 KiB per-request allowance covers headers, chunk sizes,
        // CRLF separators and the terminator, even when split across records.
        let available = if chunked {
            wanted + READ_CHUNK as u64 - charged
        } else {
            wanted - received
        };
        let limit = available.min(buffer.len() as u64) as usize;
        if limit == 0 {
            return Err(invalid());
        }
        let n = charged_read(input, budget, &mut buffer[..limit], deadline)?;
        deadline.remaining()?;
        if n == 0 {
            break;
        }
        charged += n as u64;
        received += match &mut decoder {
            Some(c) => c.consume(&buffer[..n])?,
            None => n as u64,
        };
        if charged - received > READ_CHUNK as u64 {
            return Err(invalid());
        }
    }
    phases.body_window = Some((start, deadline.now()));
    deadline.remaining()?;
    // A full payload without the mandatory last chunk is still invalid.
    if received == wanted && decoder.is_some_and(|d| !d.complete()) {
        return Err(invalid());
    }
    phases.truncated = super::body_is_incomplete(received, wanted);
    phases.body_bytes = received - before;
    phases.received_bytes = received;
    phases.response_bytes = charged;
    phases.header_bytes = offset as u64;
    phases.chunked = chunked;
    Ok(phases)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::module::NullReporter;
    use crate::network_transfer::transfer_deadline;
    use std::{cell::Cell, time::Duration};

    fn receive(input: &mut impl Read, budget: &Budget, wanted: Option<u64>) -> io::Result<Phases> {
        read_response(
            input,
            budget,
            wanted,
            Phases::default(),
            Instant::now(),
            transfer_deadline(&NullReporter::default(), &Instant::now),
        )
    }

    #[test]
    fn each_byte_boundary_preserves_status_completeness_and_budget() {
        for response in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nb\r\n3\r\nody\r\n0\r\n\r\n",
        ] {
            let offset = header_end(response).unwrap();
            for i in 0..=response.len() {
                let (a, b) = response.split_at(i);
                let budget = Budget::new(response.len() as u64);
                let result = receive(&mut a.chain(b), &budget, Some(4)).unwrap();
                assert_eq!(budget.spent(), response.len() as u64);
                assert_eq!(result.response_bytes, budget.spent());
                assert_eq!(result.header_bytes, offset as u64);
                assert!(!result.truncated);
                assert_eq!(result.received_bytes, 4);
                assert!(result.body_bytes <= 4);
                if i == offset {
                    assert_eq!(result.body_bytes, 4);
                }
                if i < offset || i == response.len() {
                    assert_eq!(result.body_bytes, 0);
                }
            }
        }
    }

    #[test]
    fn fragmented_refusals_are_terminal_for_probes_and_downloads() {
        let budget = Budget::new(1024);
        let mut reply = b"HTTP/1.1 429 Bloqu\xe9\r\n".as_slice();
        assert!(receive(&mut reply, &budget, None).is_err());
        assert!(budget.allowed().unwrap_err().to_string().contains("429"));
        for code in [301, 401, 403, 429, 503] {
            let response = format!("HTTP/1.1 {code} Unavailable\r\nRetry-After: 60\r\n\r\n");
            for i in 1..response.len() {
                for wanted in [None, Some(4)] {
                    let budget = Budget::new(1024);
                    let (a, b) = response.as_bytes().split_at(i);
                    assert!(receive(&mut a.chain(b), &budget, wanted).is_err());
                    let n = budget.spent();
                    assert_eq!(
                        n as usize,
                        if a.contains(&b'\n') {
                            i
                        } else {
                            response.len()
                        }
                    );
                    assert!(budget
                        .allowed()
                        .unwrap_err()
                        .to_string()
                        .contains(&code.to_string()));
                    assert!(
                        receive(&mut b"HTTP/1.1 200 OK\r\n\r\n".as_slice(), &budget, None).is_err()
                    );
                    assert_eq!(budget.spent(), n);
                }
            }
        }
    }

    #[test]
    fn total_header_limit_includes_every_fragment() {
        for size in [READ_CHUNK, READ_CHUNK + 1] {
            let mut reply = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nX-Pad: ".to_vec();
            reply.resize(size - 4, b'x');
            reply.extend_from_slice(b"\r\n\r\nbody");
            let (a, b) = reply.split_at(READ_CHUNK - 2);
            let budget = Budget::new(2 * READ_CHUNK as u64);
            let result = receive(&mut a.chain(b), &budget, Some(4));
            if size == READ_CHUNK {
                assert_eq!(result.unwrap().body_bytes, 4);
                assert_eq!(budget.spent(), READ_CHUNK as u64 + 4);
            } else {
                assert!(result.is_err());
                assert_eq!(budget.spent(), READ_CHUNK as u64);
            }
        }
        for response in [
            "HTTP/1.",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n",
        ] {
            let budget = Budget::new(1024);
            assert!(receive(&mut response.as_bytes(), &budget, Some(4)).is_err());
            assert_eq!(budget.spent(), response.len() as u64);
        }
    }

    struct Drip<'a> {
        now: &'a Cell<Instant>,
        bytes: &'a [u8],
    }

    impl Read for Drip<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.now.set(self.now.get() + Duration::from_millis(2));
            self.bytes.read(&mut out[..1])
        }
    }

    #[test]
    fn a_status_delivered_at_expiry_can_stop_traffic_but_never_supply_a_sample() {
        for code in [200, 429, 503] {
            let response = format!("HTTP/1.1 {code} OK\r\n");
            for wanted in [None, Some(4)] {
                let clock = Cell::new(Instant::now());
                let mut reply = Drip {
                    now: &clock,
                    bytes: response.as_bytes(),
                };
                let budget = Budget::new(1024);
                let reporter = NullReporter::default();
                let now = || clock.get();
                let deadline = transfer_deadline(&reporter, &now);
                clock.set(deadline.end - Duration::from_millis(response.len() as u64 * 2));
                assert!(read_response(
                    &mut reply,
                    &budget,
                    wanted,
                    Phases::default(),
                    clock.get(),
                    deadline
                )
                .is_err());
                assert_eq!(budget.spent(), response.len() as u64);
                assert_eq!(clock.get(), deadline.end);
                assert_eq!(budget.allowed().is_ok(), code == 200);
            }
        }
    }

    #[test]
    fn a_split_status_preserves_first_byte_time_and_checks_the_final_deadline() {
        let origin = Instant::now();
        for expire in [true, false] {
            let clock = Cell::new(origin);
            let mut reply = Drip {
                now: &clock,
                bytes: b"HTTP/1.1 200 OK\r\n\r\n",
            };
            let budget = Budget::new(1024);
            let reporter = NullReporter::default();
            let now = || clock.get();
            let deadline = transfer_deadline(&reporter, &now);
            if expire {
                clock.set(deadline.end - Duration::from_millis(6));
            }
            let result = read_response(
                &mut reply,
                &budget,
                None,
                Phases::default(),
                clock.get(),
                deadline,
            );
            if expire {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
                assert_eq!(budget.spent(), 3);
            } else {
                assert_eq!(result.unwrap().ttfb_ms, 2.0);
                assert_eq!(budget.spent(), 17);
            }
        }
    }
}
