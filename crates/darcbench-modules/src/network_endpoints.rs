//! The network endpoint allow-list.
//!
//! # This table is a security boundary
//!
//! T-AMPLIFY in `docs/THREAT-MODEL.md` excludes user-supplied network
//! destinations. Changing a measurement service requires a new build.
//!
//! # What has to be true of an endpoint before it goes in this table
//!
//! 1. **The operator documents the specific path for measurement.**
//!    A public web page or DNS service cannot substitute for a speed-test API.
//! 2. **The volume is bounded and stated.** [`TRANSFER_CEILING_BYTES`] is
//!    enforced by the module, not merely documented.
//! 3. **The reason it is here is written down.** Each entry carries its
//!    operator, its purpose and why the traffic is acceptable, in this file,
//!    next to the entry.

/// Maximum decrypted HTTP response bytes read by the client across
/// preparation, warm-ups and measured attempts, including failures.
pub const TRANSFER_CEILING_BYTES: u64 = 512 << 20;

// Require an explicit policy edit before expanding the ceiling. Recheck
// every profile's payload, overhead and request count after any change.
const _: () = assert!(
    TRANSFER_CEILING_BYTES <= 1 << 30,
    "a benchmark that can pull a gigabyte per run from a third party is an amplifier"
);
const _: () = assert!(
    TRANSFER_CEILING_BYTES >= 64 << 20,
    "a ceiling this low cannot fund a credible multi-stream measurement"
);

/// What an endpoint is used for, which decides how much traffic it sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Full phase timing plus bulk download. Only for services whose published
    /// purpose is measurement.
    Throughput,
    /// A small HTTPS ping request. The secondary service may share
    /// infrastructure with the throughput service.
    LatencyProbe,
}

/// One allow-listed endpoint.
#[derive(Clone, Copy, Debug)]
pub struct Endpoint {
    /// Hostname. A compile-time constant, never assembled from anything.
    pub host: &'static str,
    pub port: u16,
    /// Request path. For [`Role::Throughput`] it must accept a byte count.
    pub path: &'static str,
    /// Service name for operator disclosure. Routes can share a provider.
    pub operator: &'static str,
    pub role: Role,
    /// Why this host is in the table at all.
    pub justification: &'static str,
}

impl Endpoint {
    /// The throughput request path for `bytes`.
    ///
    /// The only formatting this module ever does into a request line, and the
    /// only input is a `u64` this module computed and clamped itself. No
    /// caller-supplied value reaches a URL anywhere in DARCBench.
    pub fn download_path(&self, bytes: u64) -> String {
        format!("{}{bytes}", self.path)
    }

    /// Timing requests use the documented ping route of each service.
    pub fn probe_path(&self) -> &'static str {
        match self.role {
            Role::Throughput => "/api/speed/ping",
            Role::LatencyProbe => self.path,
        }
    }
}

/// Public measurement API for scripts and agents. See
/// <https://mysygnal.net/api-docs> and <https://mysygnal.net/terms>.
/// The agent sends no uploads, account identifiers or telemetry.
pub const THROUGHPUT_ENDPOINT: Endpoint = Endpoint {
    host: "mysygnal.net",
    port: 443,
    path: "/api/speed/down?bytes=",
    operator: "MySygnal",
    role: Role::Throughput,
    justification: "Documented ping and bounded download API for scripted speed tests at https://mysygnal.net/api-docs.",
};

/// Speeed documents /ping as a speed-test primitive. This request contains
/// no target host and never uses the separate server-side diagnostics API.
/// Service identities do not imply independent routing or CDN operators.
pub const LATENCY_ENDPOINTS: &[Endpoint] = &[Endpoint {
    host: "speeed.com.br",
    port: 443,
    path: "/ping",
    operator: "Speeed",
    role: Role::LatencyProbe,
    justification:
        "Speeed documents GET /ping for latency measurement at https://speeed.com.br/en/api.",
}];

/// Every endpoint this build can contact, for disclosure in reports.
pub fn all() -> Vec<Endpoint> {
    let mut endpoints = vec![THROUGHPUT_ENDPOINT];
    endpoints.extend_from_slice(LATENCY_ENDPOINTS);
    endpoints
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    /// The allow-list must stay an allow-list.
    ///
    /// Every entry is a compile-time constant with a stated operator and a
    /// stated justification. A blank justification means somebody added a host
    /// without answering why it is acceptable to send it traffic.
    #[test]
    fn every_endpoint_is_declared_and_justified() {
        for endpoint in all() {
            assert!(!endpoint.host.is_empty());
            assert!(
                !endpoint.operator.is_empty(),
                "{}: an endpoint must name its operator so a report can say whose network a \
                 number describes",
                endpoint.host
            );
            assert!(
                endpoint.justification.len() > 40,
                "{}: an endpoint needs a real justification, not a placeholder",
                endpoint.host
            );
            assert_eq!(
                endpoint.port, 443,
                "{}: every endpoint is HTTPS; a plaintext probe would measure a different thing",
                endpoint.host
            );
            // A hostname, not a URL. Anything with a scheme or a path in the
            // host field would mean somebody was assembling requests here.
            assert!(
                !endpoint.host.contains('/') && !endpoint.host.contains(':'),
                "{}: the host field is a hostname, not a URL",
                endpoint.host
            );
        }
    }

    #[test]
    fn only_the_declared_throughput_endpoint_carries_bulk_traffic() {
        assert_eq!(THROUGHPUT_ENDPOINT.role, Role::Throughput);
        for endpoint in LATENCY_ENDPOINTS {
            assert_eq!(
                endpoint.role,
                Role::LatencyProbe,
                "{}: bulk traffic goes to the speed-test service only",
                endpoint.host
            );
        }
        assert_eq!(
            all().iter().filter(|e| e.role == Role::Throughput).count(),
            1
        );
    }

    #[test]
    fn latency_probes_span_more_than_one_operator() {
        let operators: std::collections::BTreeSet<&str> =
            all().iter().map(|e| e.operator).collect();
        assert_eq!(operators.len(), 2);
        let targets: Vec<_> = all().iter().map(|e| (e.host, e.probe_path())).collect();
        assert_eq!(
            targets,
            [
                ("mysygnal.net", "/api/speed/ping"),
                ("speeed.com.br", "/ping"),
            ]
        );
    }
    #[test]
    fn the_download_path_only_ever_carries_a_byte_count() {
        let path = THROUGHPUT_ENDPOINT.download_path(1_048_576);
        assert_eq!(path, "/api/speed/down?bytes=1048576");
        // No caller-supplied text can reach the request line: the only input is
        // an integer this module computed.
        assert!(!path.contains(' ') && !path.contains('\r') && !path.contains('\n'));
    }

    // The transfer ceiling's bounds are asserted at compile time next to the
    // constant itself, so a build that violates them does not exist. What the
    // ceiling does at run time - trimming an over-large request, holding exactly
    // under concurrent streams - is tested in `network_transfer.rs`, where the
    // budget that enforces it lives.
}
