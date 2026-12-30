//! Best-effort RSS supervision for the PHP and Node CLI processes.
//!
//! The admission estimate is also the stop threshold. A sample cannot
//! catch a spike between observations or account for grandchildren. An
//! address-space limit would include V8's reserved, uncommitted mappings.

use darcbench_inventory::telemetry::resident_bytes;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Reuse the existing exit loop. Fast exits require no status read.
pub(super) const INTERVAL: Duration = Duration::from_millis(50);

pub(crate) struct Watch {
    pub(super) limit_bytes: u64,
    observations: AtomicU64,
    unavailable: AtomicU64,
    exceeded: AtomicBool,
}

impl Watch {
    pub(crate) fn new(limit_bytes: u64) -> Self {
        Self {
            limit_bytes,
            observations: AtomicU64::new(0),
            unavailable: AtomicU64::new(0),
            exceeded: AtomicBool::new(false),
        }
    }

    pub(super) fn exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Relaxed)
    }

    /// Only called after a non-consuming wait on our still-live child.
    /// If the interpreter exits during the read, its VmRSS can be absent.
    pub(super) fn check(&self, pid: u32) -> bool {
        let bytes = std::fs::File::open(format!("/proc/{pid}/status"))
            .ok()
            .and_then(read_status);
        self.observe(bytes)
    }

    fn observe(&self, bytes: Option<u64>) -> bool {
        if let Some(bytes) = bytes {
            self.observations.fetch_add(1, Ordering::Relaxed);
            if bytes > self.limit_bytes {
                self.exceeded.store(true, Ordering::Relaxed);
            }
        } else {
            self.unavailable.fetch_add(1, Ordering::Relaxed);
        }
        self.exceeded()
    }

    pub(super) fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "limit_bytes": self.limit_bytes,
            "interval_ms": INTERVAL.as_millis(),
            "observations": self.observations.load(Ordering::Relaxed),
            "unavailable": self.unavailable.load(Ordering::Relaxed),
        })
    }
}

fn read_status(status: impl Read) -> Option<u64> {
    // Never accept a prefix as a complete reading.
    const LIMIT: usize = 16 * 1024;
    let mut text = String::with_capacity(2048);
    status
        .take((LIMIT + 1) as u64)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() > LIMIT || !text.ends_with('\n') {
        return None;
    }
    resident_bytes(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_or_unreadable_observations_remain_unknown() {
        assert_eq!(read_status(&b"VmRSS: 7 kB\n"[..]), Some(7168));
        assert_eq!(read_status(&b"VmRSS: 7 kB"[..]), None);
        assert_eq!(read_status(&b"VmRSS: 7 kB\n\xff\n"[..]), None);
        assert_eq!(read_status(&b"VmRSS: 7 kB\nVmRSS: 7 kB\n"[..]), None);
        let padded = format!("VmRSS: 7 kB\n{}\n", "x".repeat(16 * 1024));
        assert_eq!(read_status(padded.as_bytes()), None);
    }

    #[test]
    fn only_a_measured_excess_trips_the_watch_and_the_decision_sticks() {
        let watch = Watch::new(8192);
        assert!(!watch.observe(None));
        assert!(!watch.observe(Some(8192)));
        assert!(!watch.observe(Some(4096)));
        assert_eq!(
            watch.summary(),
            serde_json::json!({
                "limit_bytes": 8192, "interval_ms": 50,
                "observations": 2, "unavailable": 1,
            })
        );
        assert!(watch.observe(Some(8193)));
        assert!(watch.observe(None));
        assert!(watch.observe(Some(0)));
        assert!(watch.exceeded());
    }
}
