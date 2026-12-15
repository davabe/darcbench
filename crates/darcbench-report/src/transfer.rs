//! The opt-in handoff used by the private service. No networking or storage.

use sha2::{Digest, Sha256};

/// Keep the receiver's memory bounded even for malformed submissions.
pub const MAX_UPLOAD: usize = 8 * 1024 * 1024;
/// Pretty-printed local file accepted by the opt-in upload client.
pub const MAX_LOCAL_JSON: usize = MAX_UPLOAD * 2;
/// The offline batch reader has a separate working-set limit.
pub const MAX_RESCORE_BYTES: u64 = 32 * 1024 * 1024;
/// A retry loses at most one chunk of progress.
pub const CHUNK: usize = 256 * 1024;

/// Bind the enrolment proof to one random grant, without signing the bearer
/// credential itself. The domain separates it from a DCJ/1 bundle signature.
pub fn enrolment_message(ticket: &str) -> String {
    format!(
        "darcbench.enrol/1:{}",
        hex::encode(Sha256::digest(ticket.as_bytes()))
    )
}

/// Address the exact redacted bytes so an interrupted sender can resume only
/// the same representation. The bundle's canonical digest is a separate id.
pub fn transfer_id(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
