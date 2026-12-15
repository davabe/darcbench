# Independent checks of I/O evidence

15 December 2026

## Question and method

Can a signed result retain the same median while its reported work, elapsed
time, error counts or tail statistics disagree with the stored observations?
Yes. A median can survive an edited warm-up, a different operation count or a
changed request schedule. Recomputing the score from that median would miss
all three. A signature establishes who signed the bytes and protects them
against later edits. The producer can still sign internally inconsistent data.

The report verifier now checks completed and degraded `web.static` 2.0.0 and
`storage.mixed` 3.0.0 results using only stored evidence. It never opens a
socket or creates a storage fixture. The equations and constants are tied to
the producing versions. Cancellation or failure does not require a completed
schedule. Earlier signed records use their original evidence contracts.

Synthetic Rust tests create short in-memory records and alter individual
fields while keeping the published medians fixed. The fixtures have known
counts and ties, with no dependence on a network service, host clock or disk.
For selected mutations the tests recompute the score and sign the changed
bundle with an ephemeral key. The Endurance tests also rebuild the event
digest and terminal notifications. The six signed August records separately
check compatibility, signatures, score recomputation and historical verdicts.

## What the tail evidence can prove

For a sample of size `n > 0`, let `v` be the reported p99, `l` the number of
observations below it, and `e` the number equal to it. A nearest-rank
percentile must satisfy

```text
r = ceil(99 × n / 100)
l < r ≤ l + e ≤ n
```

Both producers use nonnegative durations with a one-nanosecond tick
`δ = 0.000001 ms`. Every duration fits within the phase window `W`. Each
of the `a = n − l − e` observations strictly above `v` must reach at least
`v + δ`. Each observation below `v` can reach at most `v − δ`. The recorded
duration sum `S` must therefore satisfy

```text
(n − l) × v + a × δ ≤ S ≤ (l + e) × v − l × δ + a × W
```

The verifier allows for binary64 addition error when checking the sum.
A QD1 chain has the additional constraint `S ≤ W` because its operations
are serial. Web responses can overlap, so their sum can exceed the window.
For 100 operations with 98 below 0.75 ms and two tied at 0.75 ms, the
maximum sum is 74.999902 ms. A sum of 75 ms fails. A count of 99 below the
candidate also fails, even with the same candidate value and final median.

These checks establish consistency with the reported counts. The individual
timings are unavailable for an independent sort. Many distributions have
the same counts and sum, so the verifier cannot reconstruct another percentile
or detect a coordinated replacement of all observations.

## Web capacity and latency

Version 2.0.0 disables TLS session resumption for the connection workload.
The verifier requires the JSON boolean `false` in `context.tls_resumption`.
Missing, null, numeric, string and true values fail the contract.

The five closed-loop capacity shapes retain each repetition, including
warm-ups. The successful request or connection rate is `completed / seconds`.
Payload throughput multiplies that rate by 1/16 MiB or 1 MiB per object. The
load interval must fit inside the outer repetition duration. Errors in measured
attempts require a warning. At least three positive measured repetitions are
needed for a published series. With insufficient small-object capacity there
is no justified latency schedule, so the verifier requires empty probe and
latency lists, zero offered load and the corresponding warning.

The open-loop phase starts at one quarter of median small-object capacity.
Only saturation can justify halving the next probe rate, with at most five
probes. The verifier replays the generator's clamped rate, whole arrival
count, worker starvation, mean schedule slip and 5% completion tolerance.
Each scheduled request must be accounted for as a success or an error.
The sender's process CPU percentage is descriptive and can exceed 100%.
The slip sum must accommodate the number of starved workers. Every successful
response includes its own dispatch delay. When all requests complete, the
slip p99 cannot exceed the response p99. With errors, the populations differ
and the sum check allows up to one phase window per failed request.

For a nonzero completion count the achieved rate implies an inner elapsed
window. This must include the planned interval and fit inside the recorded
outer duration. The mean follows from the successful response sum divided
by completed requests. The p99 uses the same repetition number, warm-up
status and duration. Zero successes require zero mean, p99, response sum
and achieved rate. Such attempts remain in an otherwise publishable series
and are excluded from the positive-value summary. Saturation, failed requests
and fewer than 100 successful responses have separate warning checks.

The Quick fixture uses 2,000 responses in 0.5 s. The first offered rate is
1,000/s. With 16 starvation events in 300 scheduled arrivals it must halve
to 500/s. Exactly 15 events would not cross the 5% threshold. The test
also checks that 15,030 ms of outer capacity windows, at least 600 ms of
probes and 1,920 ms of outer latency windows fit in 17,550 ms. Mean and
p99 describe the same phases, so counting both durations would be an error.

## Storage operations and write volume

The eight primary series share calibrated operation counts across warm-ups
and measurements. A positive repetition must span at least one nanosecond,
allowing for rounding at conversion to milliseconds. The verifier checks
batch limits, synchronous job counts, probe growth and the total for the
ramp, probes and all repetitions. For `k` operations over `t` milliseconds
the recorded units are

| Shape | Expected value |
| --- | --- |
| Sequential, 1 MiB blocks | 1000 × k / t MiB/s |
| Random or mixed, 4 KiB blocks | 1000 × k / t IOPS |
| Random write followed by data sync | t / k ms per pair |

Storage records the [calibrator's](../../crates/darcbench-core/src/harness.rs)
batch sizes without their individual times. These counts give a lower bound on
the time the module spent calibrating. Let `T` be the repetition target in
milliseconds, `d` the number of workers and `p` the current probe size in
operations.

- The next probe rounds down to a multiple of `d`. If its size `q` is below
  both the remaining allowance and the 16× growth cap, the current probe
  took at least `(T / 4) × p / (q + d)` milliseconds.
- The final probe must reach `T / 4` unless it exhausts the probe allowance.
  Reaching the repetition limit alone preserves this time requirement.
- The final extrapolation rounds to the nearest whole worker batch. If
  the selected operation count `k` falls below both the repetition limit and
  `4 × p`, the last probe took at least `T × p / (k + d / 2)` milliseconds.
  This covers clipped probes because the requested size cancels against
  the elapsed-time scaling. A forced reading of `T / 4` cannot produce
  such a small count.

The verifier adds the applicable probe bounds to the primary repetition
windows. The Quick test has 4,800 ms of repetitions. Six single probes
need at least `200 / 1.5` ms each. Each of the two QD1 tail workloads uses
probe counts `[1, 16, 64]` and selects 100 operations, contributing at least
`50 × 16 / 65 + 200 × 64 / 100.5` ms. The combined bound is about 5,879.34 ms.
A signed duration of 5,879 ms fails. A duration of 5,880 ms clears this
necessary check. Exact probe, ramp and preparation times remain unknown.

The 4 KiB QD1 read and write tails reuse the measured source durations.
At 99 operations the percentile is withheld with a warning. At 100 it must
be present. Short-run retention compares the last third of measured rates
with the first third, using medians. The ratio is inverted for the sync pair.

Mixed I/O uses separate SplitMix64 streams per phase, attempt and worker.
Each worker consumes 512 words to fill the 4 KiB buffer, then two per operation
for offset and direction. The verifier replays the write decision for each
bounded batch. The Quick test vector has 16 writes during the 64-operation
ramp, six during the first 16-operation probe, five during warm-up and
`[1, 4, 5, 4, 7]` over the measured repetitions. This gives 48 total writes.
An exact 30% split would lose information about the realized workload.

Logical writes include the initial fixture and every completed write block
in every phase. The upper bound equals the fixture size plus five shares
per phase, counting the ramp and calibration separately. One share is
600 MiB/s times the requested repetition duration. The [space and reserve
rules](2026-12-15-storage-evidence.md#fixture-integrity-and-cancellation)
allow whole-MiB fixtures from 292 MiB through 2 GiB in measured results.
Buffered, memory-backed or unknown storage requires an explicit degradation
warning. Neither the requested synchronous depth nor logical byte counts
establish physical queue depth,
persistence on media, write amplification or the absence of caches.

## Endurance replay

A standalone bundle commits to the event digest. Checking the actual
reservation requires the [event log](../../crates/darcbench-report/src/event_log.rs)
and its matching signed bundle. When a cycle window exists for an Endurance
workload with storage 3.0.0, replay requires a single passed preflight before
the first attempt. This includes custom selections. Runs blocked before
opening a cycle have no reservation to replay.

The signed synthetic case selects CPU 1.1.1, memory 3.0.0 and a 512 MiB
storage fixture for two minutes. Estimated pass time is 16 + 34 + 14 = 64 s.
The minimum of two passes gives 128 s and 10,624 MiB of write allowance.
A third cycle can start if both preceding passes return enough unused
allowance. After one measured pass with positive writes and one failed
storage attempt, less than 5,312 MiB remains. A third window then fails
verification even if cancellation left it empty. The signed bundle can
still pass score recomputation in isolation.

## Reproduce offline

From the repository root, with the locked dependencies already cached,
run the targeted verifier and historical checks.

```sh
cargo test --offline --locked -j 2 -p darcbench-report --lib -- \
    event_log::tests evidence::io_tests evidence::tests validate::tests::every_historical \
    reliability::tests::all_historical
```
