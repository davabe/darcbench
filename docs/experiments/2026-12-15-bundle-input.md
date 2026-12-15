# Signed source files and history reconciliation

## Question

Does successful offline verification cover the JSON a reviewer receives?
What does a lossless check cost on a large file, and can a local index keep
showing the result from a different file?

These are local file operations. No workload was run on the host. The
measurements use release x86_64 musl binaries built with Rust 1.97.1 on a
dual Xeon E5-2699 v3 host under concurrent development load.

| Build | Git tree of tested sources | Agent SHA-256 |
| --- | --- | --- |
| A, earlier reader | `82d2f7ff66851c9f9d123dff70f719947f6e4933` | `c5a18be685a81e2c5779044ce6db1d9f4c56321f8a227a6c802a0fa40de5638d` |
| B, structural comparison | `619c7b9920cad18f4280c340be6af5802a8ab0d5` | `15ac86a7330c8a73e89ff4ba2f7a6f677354918de56a8d9891b696d462c71718` |
| C, exact writer comparison first and index v7 | `8923d353567c079ca7e099affab0efaee84cb935` | `5ec2ef695fd00508fa606d02fbe8b3e2a0ea1abe34ab1ad366edd4d95e042986` |

A line wrap in the CLI was corrected after testing B. C includes the
formatting change. A to B also includes inventory changes. None of these
builds change the signature algorithm.

## Coverage

Use copies of the August archive's `run_091150b5bd82f17a78f8b500771d65c8`
with file SHA-256 `05774aa4157a74f094b77889e272ac7c7c401bd5b39d1242a6885195d3b8a2b7`.
Change one field at a time. Run `darcbench verify --json PATH` and record
the exit status, signature and arithmetic separately. See
[the reader tests](../../crates/darcbench-report/src/input.rs) for the
exact fixtures.

| Independent input | A | B and C |
| --- | --- | --- |
| Original, sorted keys, equivalent trailing zeros on a decimal | Accepted | Accepted |
| Added metadata or signature member | Accepted | Malformed |
| Duplicate map key using a JSON escape | Accepted | Malformed |
| Omitted null or added an absent optional member as null | Accepted | Malformed |
| Plain hostname in place of a redaction marker | Accepted | Malformed |
| Equivalent instant rewritten with a different UTC suffix | Accepted | Malformed |
| Duration increased by one millisecond | Invalid signature, arithmetic matched | Same |

The seven lossy changes used to pass because deserialization or subsequent
serialization destroyed the difference. Both new paths reject these inputs
before making signature claims. The generic path consumes each decoded key
once and compares one module at a time. C first streams the agent's compact
or indented encoding against the source. Any mismatch still requires the
full structural check. JSON formatting differences remain acceptable.

The six originals and six earlier NUMA experiments passed. Rechecking 392
private bundle/event pairs on both B and C preserved the expected outcomes
for 326 current completed runs, 40 cancellations, 24 failures and two
legacy completions. A consistent cancellation can return 3. The separate
private service test refused a lossy upload and kept the next valid batch
input in position two. The service continues to require an exact compact
redacted upload.

## Cost and uncertainty

A first screen using a copied module list and the old signature gave
165.52, 270.83 and 207.52 ms on 10,167,455 bytes for A, B and C. These
were separate blocks with a deliberately invalid signature. To control
order effects and check actual writer output, repeat as follows.

1. Read the original with `Bundle::from_json`. Repeat its module list 72
   times in order, sign once with a disposable test key and serialize via
   `serde_json::to_vec_pretty`, `to_vec`, and `to_vec` of the sorted
   `serde_json::Value`. The three encodings must have identical bundle
   digests. The repeated plans are synthetic and invalid as measurements.
2. Run the verifier on the same three files under `taskset -c 34-35` and
   `nice -n 10`. Record monotonic time around each fresh process including
   GNU time, maximum RSS, user and system time, exit status and signature.
3. Warm up once per build and file. Use 12 blocks in order ABC, CBA, CAB,
   BAC, BCA, ACB, CAB, BAC, BCA, ACB, ABC, CBA. Rotate the starting file
   each block. All 117 invocations returned 3 with a valid signature.
   Retain all timings. Exclude the nine planned warm-ups from estimates.

| JSON encoding | Bytes | A ms | B ms | C ms | C vs B | C vs A |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Indented | 10,166,647 | 182.68 | 261.81 | 207.30 | −21.22% | +14.08% |
| Compact | 5,234,744 | 169.01 | 244.82 | 187.13 | −23.95% | +9.41% |
| Sorted | 5,234,744 | 170.17 | 243.87 | 244.11 | +0.38% | +43.47% |

Times are medians. Percentage changes are medians of within-block ratios
minus one. The third to tenth ordered C vs B changes were −23.70 to
−18.66%, −26.97 to −21.30% and −1.14 to +1.48% respectively. Full spans
were −31.88 to −2.99%, −44.28 to −11.44% and −27.13 to +16.52%. The first
two encodings improved in every block. Sorted input retained the higher
cost of the independent comparison. Median maximum RSS in KiB for A/B/C
was 20160/20160/20160, 16950/15870/16948 and 16928/15856/16430. These
are observations with a shared machine and file cache. No independence
or general speedup is assumed. Keep the strict check and the writer path.

## Restored and unreadable history

Create a disposable private home, initialize a fresh identity and put a
copy of the original under its own run directory. Use `status --json`
after each step. Independently verify the files. Replacing the bundle
with the edited duration above on a new inode at the original size and
mtime left A and B showing 295416 ms. C refreshed to 295417 ms. All three
verifiers rejected that signature. A listing alone cannot verify a run.

After truncating 100 bytes, A and B warned but continued showing the old
row twice. C reported zero rows both times without removing the file. The
same exclusion applied to an unknown metadata field. Restoring the original
recovered the row. Migrating a copy of A's SQLite v6 database to v7 and
opening it twice preserved the run ID, duration, total, canonical digest
and file SHA-256. The new identity check remains a cache optimization.
Concurrent replacement and coarse filesystem timestamps are reasons to
keep verifying the original evidence.

## Duplicate event members

A valid signature on a bundle alone cannot settle the interpretation of an
ambiguous event log. The previous JSON value parser collapsed duplicate
keys before hashing. Test a 215-event log with its original bundle and
change one line at a time. Prepend a second `seq` member, spell the extra
key as `s\u0065q`, duplicate a nested module identifier, then try a
duplicate sequence number in the last notification outside the signed
prefix. Keep the original member last in each case.

Before the change all four ambiguities passed. The candidate reports
inconsistent evidence at line 1 or 215 and returns 3. The separate bundle
signature remains valid. Both builds accepted unchanged input and harmless
spacing. Both rejected an extra field in the signed prefix because the
digest changed.

Check uniqueness at each object depth after JSON escape decoding. Bound
each event to 16 MiB of JSON before parsing, excluding a line ending.
The 392 retained regressions above contain 65,876 events. The largest
observed record was 140,015 bytes. All previous outcomes survived replay.
These observations describe this collection only. A later workload that
adds larger event payloads must revisit the bound.
