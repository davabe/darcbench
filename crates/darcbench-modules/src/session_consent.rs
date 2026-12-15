//! Live, endpoint-bound consent for darcbench.external/2.
//!
//! Tickets are portable data. Only the listener at the advertised address can
//! answer a fresh challenge there. No object or report credential travels in
//! that request. TLS is still required to protect plaintext traffic from an
//! active intermediary. See docs/THREAT-MODEL.md, T-AMPLIFY.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use darcbench_protocol::external::{Refusal, SessionToken, MAX_EXTERNAL_BODY_BYTES};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

use crate::external_session::{SessionError, Ticket};
use crate::web_connection::Connection;
use crate::web_origin::success_head;

const PATH: &str = "/.well-known/darcbench/2/";
const TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_BYTES: usize = 8 + 32;

fn master(token: &SessionToken) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, token.to_hex().as_bytes())
}

fn credential(token: &SessionToken, role: &[u8]) -> Result<SessionToken, SessionError> {
    let tag = hmac::sign(&master(token), role);
    hex::encode(tag.as_ref())
        .parse()
        .map_err(|_| SessionError::Ticket("invalid session credential".into()))
}

pub(crate) fn object_token(token: &SessionToken) -> Result<SessionToken, SessionError> {
    credential(token, b"darcbench.external/2/objects")
}

pub(crate) fn report_token(token: &SessionToken) -> Result<SessionToken, SessionError> {
    credential(token, b"darcbench.external/2/report")
}

/// Bind the proof to both socket addresses, certificate, session id and every
/// offered limit. Re-encode the typed ticket on each side in wire field order.
fn proof_key(ticket: &Ticket) -> Result<hmac::Key, SessionError> {
    let mut binding = hmac::Context::with_key(&master(&ticket.token));
    binding.update(b"darcbench.external/2/consent\0");
    binding.update(ticket.encode()?.as_bytes());
    Ok(hmac::Key::new(hmac::HMAC_SHA256, binding.sign().as_ref()))
}

/// Challenge and response use disjoint transcripts. A reflected request
/// cannot answer a challenge even if a server echoes arbitrary bytes.
fn transcript(nonce: &[u8], time: Option<&[u8]>) -> Vec<u8> {
    match time {
        None => [b"generator\0".as_slice(), nonce].concat(),
        Some(ms) => [b"origin\0".as_slice(), nonce, ms].concat(),
    }
}

#[derive(Debug)]
pub(crate) struct Challenge([u8; 64]);

impl Challenge {
    pub(crate) fn parse(target: &str) -> Option<Self> {
        let mut raw = [0; 64];
        hex::decode_to_slice(target.strip_prefix(PATH)?, &mut raw).ok()?;
        Some(Self(raw))
    }
}

pub(crate) struct Consent {
    key: hmac::Key,
    deadline: Instant,
    reserved: AtomicU64,
}

impl std::fmt::Debug for Consent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Consent").finish_non_exhaustive()
    }
}

impl Consent {
    pub(crate) fn new(ticket: &Ticket, deadline: Instant) -> Result<Self, SessionError> {
        Ok(Self {
            key: proof_key(ticket)?,
            deadline,
            reserved: AtomicU64::new(0),
        })
    }

    pub(crate) fn answer(&self, challenge: &Challenge) -> Option<[u8; RESPONSE_BYTES]> {
        let (nonce, tag) = challenge.0.split_at(32);
        hmac::verify(&self.key, &transcript(nonce, None), tag).ok()?;
        let left = self.deadline.checked_duration_since(Instant::now())?;
        let ms = u64::try_from(left.as_millis()).ok()?.to_be_bytes();
        let proof = hmac::sign(&self.key, &transcript(nonce, Some(&ms)));
        let mut body = [0; RESPONSE_BYTES];
        body[..8].copy_from_slice(&ms);
        body[8..].copy_from_slice(proof.as_ref());
        Some(body)
    }

    /// Charge a whole response before writing. A failed write never refunds
    /// the budget. All concurrent connections on this listener share it.
    pub(crate) fn reserve(&self, bytes: u64) -> bool {
        let mut used = self.reserved.load(Ordering::Acquire);
        // A concurrent reservation can consume both the remaining bytes and
        // the remaining session time. Recheck both on every retry.
        while Instant::now() < self.deadline {
            let Some(total) = used.checked_add(bytes) else {
                return false;
            };
            if total > MAX_EXTERNAL_BODY_BYTES {
                return false;
            }
            match self.reserved.compare_exchange_weak(
                used,
                total,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => used = observed,
            }
        }
        false
    }

    pub(crate) fn reserved_bytes(&self) -> u64 {
        self.reserved.load(Ordering::Acquire)
    }
}

fn no_proof() -> SessionError {
    Refusal::NotATarget {
        detail: "no valid live proof for this ticket at the advertised origin".into(),
    }
    .into()
}

fn verify(
    key: &hmac::Key,
    nonce: &[u8; 32],
    body: &[u8; RESPONSE_BYTES],
) -> Result<Duration, SessionError> {
    let (ms, tag) = body.split_at(8);
    hmac::verify(key, &transcript(nonce, Some(ms)), tag).map_err(|_| no_proof())?;
    Ok(Duration::from_millis(u64::from_be_bytes(
        ms.try_into().map_err(|_| no_proof())?,
    )))
}

/// Exactly one short exchange. No discovery, redirects, retries or reusable
/// credentials. The local deadline conservatively charges the full RTT.
pub(crate) fn confirm(ticket: &Ticket) -> Result<Instant, SessionError> {
    let key = proof_key(ticket)?;
    let mut nonce = [0u8; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| SessionError::Ticket("no entropy for the challenge".into()))?;
    let tag = hmac::sign(&key, &transcript(&nonce, None));
    let request = format!(
        "GET {PATH}{}{} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        hex::encode(nonce),
        hex::encode(tag.as_ref()),
        ticket.origin
    );
    let tls = ticket.tls_config()?;
    let start = Instant::now();
    let mut stream =
        Connection::connect(ticket.origin, tls.as_ref(), TIMEOUT, Some(start + TIMEOUT))
            .map_err(|_| no_proof())?;
    stream
        .write_all(request.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|_| no_proof())?;
    let head = success_head(RESPONSE_BYTES, true);
    let mut reply = vec![0; head.len()];
    stream.read_exact(&mut reply).map_err(|_| no_proof())?;
    if reply != head.as_bytes() {
        return Err(no_proof());
    }
    let mut body = [0; RESPONSE_BYTES];
    stream.read_exact(&mut body).map_err(|_| no_proof())?;
    let remaining = verify(&key, &nonce, &body)?;
    if remaining > Duration::from_millis(ticket.offer.expires_in_ms) {
        return Err(no_proof());
    }
    let end = start.checked_add(remaining).ok_or_else(no_proof)?;
    if end <= Instant::now() {
        return Err(SessionError::Expired);
    }
    Ok(end)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn consent() -> Consent {
        Consent {
            key: hmac::Key::new(hmac::HMAC_SHA256, &[9; 32]),
            deadline: Instant::now() + TIMEOUT,
            reserved: AtomicU64::new(0),
        }
    }

    #[test]
    fn replay_expiry_reflection_and_changed_lifetimes_fail_closed() {
        let mut origin = consent();
        let nonce = [7; 32];
        let tag = hmac::sign(&origin.key, &transcript(&nonce, None));
        let mut challenge = Challenge([0; 64]);
        challenge.0[..32].copy_from_slice(&nonce);
        challenge.0[32..].copy_from_slice(tag.as_ref());
        let mut answer = origin.answer(&challenge).unwrap();
        assert!(verify(&origin.key, &nonce, &answer).unwrap() <= TIMEOUT);
        assert!(verify(&origin.key, &[8; 32], &answer).is_err());
        answer[7] ^= 1;
        assert!(verify(&origin.key, &nonce, &answer).is_err());
        answer[8..].copy_from_slice(tag.as_ref());
        assert!(verify(&origin.key, &nonce, &answer).is_err());
        origin.deadline = Instant::now();
        assert!(origin.answer(&challenge).is_none());
        assert!(!origin.reserve(1));
    }

    #[test]
    fn reservations_include_the_last_byte_but_never_wrap() {
        let origin = consent();
        assert!(origin.reserve(MAX_EXTERNAL_BODY_BYTES - 1));
        assert!(!origin.reserve(u64::MAX));
        assert!(origin.reserve(1));
        assert!(!origin.reserve(1));
        assert_eq!(origin.reserved_bytes(), MAX_EXTERNAL_BODY_BYTES);
    }

    #[test]
    fn concurrent_reservations_charge_only_complete_responses() {
        let origin = consent();
        assert!(origin.reserve(MAX_EXTERNAL_BODY_BYTES - 13));
        let start = std::sync::Barrier::new(8);
        let accepted = std::thread::scope(|scope| {
            let clients: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        origin.reserve(4)
                    })
                })
                .collect();
            clients
                .into_iter()
                .map(|client| client.join().unwrap())
                .filter(|&granted| granted)
                .count()
        });
        assert_eq!(accepted, 3);
        assert_eq!(origin.reserved_bytes(), MAX_EXTERNAL_BODY_BYTES - 1);
        assert!(origin.reserve(1));
        assert!(!origin.reserve(1));
    }
}
