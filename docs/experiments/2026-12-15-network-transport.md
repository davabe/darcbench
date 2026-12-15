# HTTPS transport and concurrent download evidence

2026-12-15 · `network.transfer` 3.0.0 and 4.0.0 · local engineering study

## Questions

1. Could a reported four-stream rate come from sequential work?
2. Could a split response reject a well-formed transfer or hide a refusal?
3. Can the signed record account for the application bytes and the path
   used, even on a failed or cancelled run?

All observations here use synthetic traces or an offline virtual link.
There were no benchmark requests to live providers. The published
[MySygnal API](https://mysygnal.net/api-docs) and
[Speeed API](https://speeed.com.br/en/api) describe dedicated speed-test
paths. Their documentation cannot establish live compatibility, independent
routing, service capacity or future permission. Review the
[request budget and policies](../BENCHMARK-METHODOLOGY.md#network)
before field work. The previous client sent HTTP GET requests to the
roots of three DNS service sites as secondary timing probes. The previous
endpoint description covered only handshakes. Version 4 retires those
requests and replaces the download destination. No historical bundle or
scoring coefficient changes.

## Deterministic cases

Four response bodies each carry 1,000,000 timed bytes over 500 ms.
Set `common = max(0, min(end) - max(start))` and divide 32,000,000 bits by
the full span. Version 3 checks individual durations and accepts a positive
span even when all streams run sequentially.

| Body starts, ms | Common, ms | v3 Mbit/s | v4 Mbit/s |
|---|---:|---:|---:|
| 0, 0, 0, 0 | 500 | 64 | 64 |
| 0, 100, 200, 300 | 200 | 40 | 40 |
| 0, 100, 200, 495 | 5 | 32.161 | 32.161 |
| 0, 100, 200, 496 | 4 | 32.129 | withheld |
| 0, 500, 1000, 1500 | 0 | 16 | withheld |

The 496 ms case reproduced a positive 32.1285140562249 Mbit/s before
the client change. The independent verifier replays both policies.
The cut-off extends the existing 5 ms minimum to the shared interval.
It is a necessary overlap check. Five milliseconds cannot demonstrate
sustained concurrency, and the overlapping portion alone would inflate
the estimated rate if used as the denominator.

Split fixed and [chunked](https://www.rfc-editor.org/rfc/rfc9112.html#section-7.1)
responses at every byte boundary. Check conservation across the opening
read, counted payload and overhead. Additional cases cover a 64 KiB
header, conflicting lengths, truncated chunks, cancellation, worker
launch failure and 301, 401, 403, 429 and 503 statuses. A failing regression
test also showed that a status completed exactly at request expiry could
be discarded before registering the refusal. The client now latches any
delivered refusal before discarding a late timing. It accepts non-UTF-8
octets in [reason phrases](https://www.rfc-editor.org/rfc/rfc9112.html#section-4).

```sh
cargo test --locked -p darcbench-modules --lib -- network_transfer:: network_endpoints::
cargo test --locked -p darcbench-report --lib -- evidence::network::
```

## Full binary exercise

The first development build used Linux x86-64 musl and Rust 1.97.1.
Its SHA-256 was
`87f04f2ba831b3f18251fc28be1088e2bf700c825ec1232efe4b6df6a5e4631c`.
This build preceded the additional late-status tests and correction.

Use a disposable offline QEMU TCG guest, Linux 6.8.0-155, two vCPUs,
6 GiB, initial loopback only, no virtual NIC and no default route.
Inside that guest only, put the HTTPS origin and the agent at opposite
ends of a veth pair in two network namespaces. Use IPv4 documentation
addresses on one boot and IPv6 documentation addresses on another.
Resolve both compiled names locally to the origin. Issue a short-lived
guest certificate for both names, trust its ephemeral test root in the
guest process and keep certificate verification enabled. Run the agent
as UID 1000 with no capabilities. The fixture drops to UID 1001 after
binding. Do not change host name service or trust configuration.

For each case use `doctor` and the workload selection
`--profile quick --modules network.transfer --json` in this isolated
environment. A pass of the preview precedes all runs of a boot.
Preserve the original bundles, event streams, resource use and fixture
request log privately. Check `verify` with the matching `--events`,
including failure cases. An invalid run can have a valid signature,
consistent evidence and a correctly recomputed scorecard.

The fixture emits the start of the HTTP status line, the rest of the
line and the headers in separate writes with 4 ms gaps. It alternates
fixed-length and chunked bodies, using 512 blocks of 16 KiB for each
8 MiB payload. The interrupted case sends SIGINT after the first
download starts. The short case closes the second download after
400 chunks. The first multi-stream refusal occurs on download seven,
with up to three other requests already in flight.

| Route and case | HTTP requests | Charged bytes | Wall s | Module | Metrics |
|---|---:|---:|---:|---|---:|
| IPv4 preparation 429 | 1 | 43 | 1.67 | Failed | 0 |
| IPv4 first download 429 | 14 | 537 | 3.55 | Failed | 0 |
| IPv4 interrupted | 14 | 393,754 | 3.68 | Cancelled | 0 |
| IPv4 complete | 43 | 251,721,614 | 46.44 | Completed | 7 |
| IPv6 secondary ping 429 | 3 | 98 | 1.92 | Failed | 0 |
| IPv6 first group 429 | 23 | 50,344,899 | 15.38 | Failed | 0 |
| IPv6 short | 43 | 249,885,705 | 45.55 | Degraded | 7 |
| IPv6 complete | 43 | 251,721,614 | 46.28 | Completed | 7 |

On both complete paths, 30 downloads contained 251,658,240 payload bytes.
The signed total included a further 63,374 bytes of framing, headers and
probes. All 30 stream records identified the intended family. Across all
six groups, including warm-up, common intervals ranged from 2.433 to
2.781 s for IPv4 and 2.655 to 2.973 s for IPv6. The short response recorded
6,553,600 payload bytes and 6,556,847 charged bytes. Its measured sample
stayed in place at zero. The metric survived on four other measurements.
All eight sets of signatures, evidence, recomputed scores and event streams
agreed. Failed and cancelled runs remained invalid.

Two earlier harness failures remain in the private logs. The first IPv4
origin could not read its scenario file in the agent's private directory.
That signed measurement failed with zero response bytes. Move only the
fixture control file outside that directory. The first IPv6 initramfs
omitted the virtual link tooling and exited before measurement.

The table contains one observation per scenario. Byte conservation, exact
request ceilings and eligibility are the relevant tests. Wall times and
the amount consumed before cancellation or refusal depend on scheduling.
No field latency, sustained Internet capacity or difference between IP
families can be inferred.
