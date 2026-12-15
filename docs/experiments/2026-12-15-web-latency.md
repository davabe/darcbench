# Web latency under relative load

## Question

Can a reader reconstruct the request rate and whole-process CPU usage
for each repetition? How many observations support a p99 in each window?
The initial [polling experiment](2026-12-15-run-guards.md) found 142–179
successful responses per measured window on this emulator. One success
lay above the nearest-rank p99 position. A second cohort checked how
often that happened in both Quick and Standard workloads.

## Protocol

Run [the clock probe](../../scripts/study-web-clock.py) on a development
host with Python 3.10 or later. The native light-activity probe and its
limits are described in [methodology](../BENCHMARK-METHODOLOGY.md#clock-evidence).
It returned a zero delta 24 times in 32 trials with the older tick method.
The process clock in 2.1.0 returned a positive delta in all 32.

For the workload trial, use a fresh offline x86-64 guest running Linux
6.8.0-155, 6 GiB, two vCPUs, QEMU 8.2 TCG with one thread per vCPU,
emulator affinity 30–33, loopback only, agent UID 1000. Use Rust 1.97.1
release musl builds. A uses `web.static` 2.0.1 and B uses 2.1.0. Run
Quick first, then Standard, each in order ABBA BAAB BAAB ABBA. Each
agent invocation uses fresh private state. These are Custom results
because they select just one module. Keep all results in original order.

```sh
darcbench doctor --profile "$profile" --modules web.static --json
darcbench run --profile "$profile" --modules web.static --json
darcbench verify "$dir/bundle.json" --events "$dir/events.ndjson" --json
darcbench report "$id" --diagnostics
darcbench report "$id" --html
```

Check admission before running. Keep `bundle.json`, `events.ndjson` and
`resources.json` per child in `clock-NN-PROFILE-ARM` directories numbered
00 to 31, with lowercase profile and arm. Record wall seconds through JSON
decoding, child user and system seconds, exit code and run status. After
independent verification run
`python3 -I scripts/study-web-windows.py "$root"`. The script checks
identity, sequence, counts and rank membership. For B it reconstructs
successes × 10⁹ / window ns and 100 × CPU ns / window ns, with 10⁻¹⁴
relative tolerance for independent floating-point evaluation. The Rust
verifier uses the exact producer calculation from the signed durations.

## Findings

The 32 runs gave 240 windows including 48 warm-ups. All modules completed.
Signatures, published scores, evidence and event logs verified. The analysis
reconstructed all 120 B windows. All process CPU observations were available.
No B delta was an exact multiple of 10 ms. CPU spans all process threads
including the origin, so a value above 100% is possible.

| Profile | Arm | Offered requests/s | Measured successes per window | Total successes | Late pickups | Positions above p99, 1 / 2 |
|---|---|---:|---:|---:|---:|---:|
| Quick | A | 514.14–638.07 | 154–191 | 6,875 | 111 | 40 / 0 |
| Quick | B | 515.09–600.35 | 154–180 | 6,475 | 95 | 40 / 0 |
| Standard | A | 554.97–698.30 | 166–209 | 10,619 | 116 | 49 / 7 |
| Standard | B | 587.48–676.78 | 176–203 | 10,829 | 133 | 49 / 7 |

No request failed and no window triggered the saturation rule, including
warm-ups. Late pickups occurred in both arms. All 16 adjacent pairs used
the same 25% of each run's small keep-alive capacity. **Zero pairs offered
the same absolute request rate.** Response latency at these loads cannot
answer which implementation is faster under identical demand.

| Profile | B window ms, min / median / max | B CPU ms, min / median / max | A / B wall s, medians | Paired wall change %, median [min, max] |
|---|---|---|---|---|
| Quick | 300.06 / 301.02 / 304.00 | 289.67 / 312.56 / 332.67 | 12.328 / 12.307 | −0.415 [−1.887, +0.287] |
| Standard | 300.08 / 300.78 / 301.98 | 294.68 / 322.70 / 337.28 | 17.752 / 17.800 | +0.211 [−1.131, +0.685] |

Clock spans include warm-ups. Wall changes use 100 × (B/A − 1) on eight
adjacent pairs per profile. Neither median crossed the +15% investigation
threshold. Concurrent builds and guests, one boot and software emulation
limit interpretation. The experiment checked recording and reconstruction
under load. These numbers cannot establish hardware capacity or equivalence
of overhead.

## Why show the counts

With n successful responses, rank is ceil(0.99n) and floor(n/100)
positions lie above it. Ties can reduce the count of strictly slower
responses. In this cohort the two counts agreed. Across 178 of 192
measured windows just one response was slower. Each repetition contributes
its own p99 to a median. Pooling 34,798 successes would change the question.

The [frozen model test](../../crates/darcbench-scoring/tests/model_contracts.rs)
keeps two 50 ms responses and increases the number of 0.5 ms responses
from 197 to 198. The nearest-rank p99 goes from 50 to 0.5 ms. Holding
every other input at its anchor, including mean latency, isolates a
factor of 100^(1.25/7.25) in Web and 100^((1.25/7.25) × (0.18/0.84))
in the Standard total, about +18.55%. This sensitivity exercise does
not estimate an observed gain or prescribe a new cutoff. A future
fixed-demand protocol needs its own acceptance criteria and calibration.

## Private evidence identifiers

| Artifact | SHA-256 |
|---|---|
| Plan | `e202867dfc55d1ac18e98c05136f79b182e4d3d6ae7c38c799b4c1f49797e949` |
| Guest init | `8636a7b31b15a19ecf6fa4722c2e668c37a98c5287996ba6e1394bf1309291ca` |
| A | `dabeb7de9d049db4258cba7b89d7cd9b42c79d2877da15f5f64dc8920ca22547` |
| B | `5c1abbbb84193ad84adec35ec3cf19b2af838d93739ef6f31883e5ed75ae9ff6` |
