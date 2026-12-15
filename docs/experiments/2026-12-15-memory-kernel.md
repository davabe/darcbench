# Testing the minimum pass count in memory.bandwidth

## Decision and prior evidence

Keep the production minimum at one calibrated kernel pass. On H3 the
one-pass gather already took about 480 ms per measured repetition in both
profiles. Neither series exceeded the 15% CV threshold. The historical data
cannot establish how a higher floor would affect stability or cost on the
same machine.

The following summaries come from the six [August bundles](../../corpus/2026-08)
and use the host labels in [Field evidence](../FIELD-EVIDENCE.md). All rows
describe `memory.bandwidth` 1.0.0 and `random_read.single`. Size is the payload
in `context.plan.single_bytes`. Passes come from
`context.calibration["random_read.single.passes"]`. Duration is the median of
the retained non-warm-up sample durations. CV is the recorded throughput
coefficient of variation.

| Host | Profile | MiB | Passes per repetition | Measured repetitions | Duration, ms | CV |
|---|---|---:|---:|---:|---:|---:|
| H1 | quick | 32 | 7 | 5 | 188.5 | 0.16% |
| H1 | deep | 32 | 18 | 11 | 487.1 | 0.10% |
| H2 | quick | 40 | 4 | 5 | 209.4 | 0.17% |
| H2 | deep | 40 | 10 | 11 | 523.9 | 0.14% |
| H3 | quick | 180 | 1 | 5 | 480.9 | 5.69% |
| H3 | deep | 180 | 1 | 11 | 485.8 | 3.94% |

The H3 metrics above 15% CV were `cache_read.multi` in quick and
`sequential_write.multi` and `sequential_copy.single` in deep. They used
19,461, 57 and 15 passes respectively. These observations concern the old
workload and the historical CV rule. They do not identify the cause of the
spread. The current [sampling policy](2026-12-15-adaptive-coverage.md)
requires agreement between CV and scaled relative MAD.

## What version 3 measures

The [kernel implementation](../../crates/darcbench-core/src/memory_bandwidth.rs)
and [manifest](../../benchmarks/memory/memory.bandwidth.json) define the
workload. Results across the major version boundary are incomparable.

- A preparation team fills the buffers outside the clock. The single-thread
  shape prepares and measures on the coordinator. A multi-thread shape uses
  separate unpinned preparation and measurement teams. The [NUMA study](2026-12-14-memory-numa-first-touch.md)
  found large, directionally different changes across kernels. The present
  design cannot establish local placement or per-socket peak bandwidth.
- Every worker must launch before the start barrier opens. Each worker
  records its own start immediately before entering the kernel and its finish
  after the kernel returns. The elapsed time spans the earliest start to
  the latest finish, including any scheduling gaps between those events.
  The old coordinator could begin timing after a worker had started.
  Thread creation and joining stay outside this interval.
- Rates count useful payload bytes. A read, fill or gather counts one stream,
  a copy counts two and a triad counts three. Each pass exposes the complete
  destination slice to `black_box`. Fill values advance across successive
  passes. These are compiler optimisation precautions. No hardware counters
  identify transactions, cache misses or writeback volume.
- A gather visits every u64 payload element via a sequential u32 index
  stream. Its reported rate excludes index bytes. A dependent chase follows
  65,536 u32 links per pass. The cursor carries through probes, warm-ups and
  repetitions. Multiple slots can share a cache line. A full cycle visits
  every slot, while an individual chunk can be shorter than the cycle or wrap
  around it. Latency includes instruction and address translation costs.
- Both random kernels use the existing deterministic single-cycle mapping.
  Worker index `i`, starting at zero, gets the base seed XOR
  `(i * 0x9E3779B9) mod 2^64`. Seeds and shapes must match within a pair.
- The sizing target is four times the reported LLC in aggregate and four
  times L2 per multi-thread worker. Budget limits take precedence. An
  aggregate below twice LLC or a slice below twice L2 raises a warning.
  This is a sizing heuristic. Different sockets may have separate last-level
  caches and sibling threads may share private caches.

## Bounded diagnostic

The Linux-only mode of [darcbench-characterise](../../crates/darcbench-characterise/src/main.rs)
runs one non-cache metric once per invocation. The ordinary characterisation
suite and agent expose no minimum-pass override. The diagnostic emits a CSV
row per repetition on stdout and one NDJSON provenance record on stderr
after success. It produces no score or signed bundle.

An example control uses the historical H3 working-set size and an explicit
seed. Use an optimised build on an authorised, idle test host.

```sh
./target/release/darcbench-characterise \
  --profile quick --label block01-A \
  --memory-metric random_read.single --memory-working-set-mib 180 \
  --memory-min-passes 1 --memory-seed 42 \
  > block01-A.csv 2> block01-A.ndjson
```

For the paired treatment use label and output stem `block01-B` and
`--memory-min-passes 2`. Keep every other input fixed. The metric suffix
selects one worker for `.single` or two for `.multi`. The latency kernel has
only a single-thread shape. Cache-resident scans require measured cache
sizing and cannot use the explicit buffer override.

- Each buffer is 1–256 MiB, default 128 MiB. The diagnostic requires room
  for three buffers per worker within 25% of Linux effective available
  memory from the agent's inventory logic. A known finite cgroup limit with
  unreadable current usage gives no verified headroom. A 180 MiB single
  worker therefore requires at least 2,160 MiB effective available memory.
  The check is a snapshot and cannot prevent later memory pressure or an OS
  out-of-memory kill. Thread stacks and allocator overhead are additional.
- The floor is 1–4 kernel passes, default 1. `--passes` counts whole-suite
  invocations and must be omitted or set to 1. The same calibration and
  profile schedule run in both arms. The effective count is the larger of
  the calibrated count and the requested floor. A floor of two may have
  no effect. Preserve and report those pairs.
- The 60-second limit is cooperative and covers preparation, calibration
  and sampling. Checks occur during worker launch, permutation construction
  and between batches. Short scans use batches up to 8 MiB of payload,
  gathers up to 2 MiB and dependent loads one chunk at a time. A scan
  larger than 8 MiB completes one pass before checking again. This avoids a
  shared cancellation lock on every short scan. An allocation, system call
  or individual copy can delay cancellation. A timeout, allocation error,
  incomplete team or failed worker invalidates the run. Record the exit code
  and retain failures when summarising costs and completion rates.
- The diagnostic fixes size explicitly. Cache topology is unknown and marked
  as assumed. No measured cache hierarchy or NUMA placement can be inferred
  from this mode. A seed controls order only for the two random kernels.
  With no explicit seed, both use the production corpus seed.

## Paired analysis plan

1. Predeclare the metric, profile, size, seed schedule, block count, thermal
   and external-load criteria before comparing outcomes. Record build target,
   binary hash, compiler, power policy, memory limits and CPU placement.
   Use at least ten paired blocks for an exploratory comparison. Randomise
   or counterbalance AB and BA order. A new seed may be used across blocks,
   provided both arms within each block share it.
2. Check `context.seed` as a decimal string, `context.threads`,
   `context.target_rep_ms`, `context.plan`, `context.sampling` and
   `context.diagnostic`. Keep the probe history, calibrated count, effective
   count and budget for each run. Flag mismatched pairs and distinguish
   cases where the floor was inactive. Do not select pairs by observed CV.
3. Retain warm-ups, mark them separately and exclude them from estimates.
   Compare the median throughput, CV, scaled relative MAD, elapsed time and
   any adaptive extension for each invocation. Compare the same initial
   number of measured repetitions as a sensitivity check. Weight each
   paired block equally so an extended run does not count twice.
4. Report paired changes in stability alongside throughput and total wall
   time including setup. Show the distribution of paired differences and
   flag order effects. Repetitions share state and do not form independent
   replications. A one-host result can motivate a wider study, but cannot
   establish an anchor or justify changing the default across all kernels.

## Single-worker physical comparison on 15 December 2026

The primary hypothesis was that raising the minimum from one pass (A)
to two (B) reduces within-run sample CV. All twelve balanced randomised
pairs completed on one dual-socket Linux machine. A 16 MiB safety pilot
preceded the 180 MiB comparison above. The process ran at nice +10 on
one logical CPU with dynamic frequency scaling. Its SMT sibling was
unreserved. Keep the result local to this kernel, profile, placement,
machine and observation period.

The exploratory Linux release build of `darcbench-characterise` used
Rust 1.97.1 on a working tree based on `e614bed`. The executable had
SHA-256 `b41414a2b3cd451cbb25c805232df1b1cf8520c911a6e2f08c6f9942fcffb362`.
The working tree included changes that had yet to be committed. The
private experiment directory retains that executable, the plan, hashes,
CSV rows, provenance, timing and resource counters. This experiment
predates the release build. No score or public run is derived from it.

Use the Quick command above with seed 42. The pair order was
`AB BA AB AB AB BA AB BA AB BA BA BA`.
Leave 1.5 s between invocations. Each invocation had one warm-up and
five measured samples. All 144 durations and useful-byte rates agreed
with the recorded work to within 10⁻¹² relative error. Calibration chose
one pass in all 24 invocations, so the treatment was active in every pair.
Quick uses a fixed sample count. This experiment cannot measure adaptive
stopping.

| Per-invocation statistic | A, median | B, median | Paired change, median | Exploratory 95% interval |
|---|---:|---:|---:|---:|
| Sample CV | 0.557% | 0.447% | −0.217 pp | [−0.574, +0.231] pp |
| Scaled relative MAD | 0.332% | 0.277% | −0.077 pp | [−0.358, −0.031] pp |
| Throughput | withheld | withheld | +0.174% | [−0.064, +0.473]% |
| Entire invocation | withheld | withheld | +62.54% | [+62.20, +63.39]% |

Compute differences within each block before taking the median.
CV uses sample standard deviation. Relative MAD uses 1.4826 times
median absolute deviation divided by the median. Dispersion changes are
B minus A in percentage points. Throughput change is 100 × (B/A − 1).
For each statistic separately initialise
Python's `random.Random(20261215)` and resample 12 complete pairs with
replacement 20,000 times using `choices`. Take the 2.5 and 97.5 percentiles
of the bootstrap medians by inclusive linear interpolation. The intervals
describe sampling uncertainty across these blocks under exchangeability.
Serial dependence, multiple secondary outcomes and order effects limit
interpretation. The primary decision uses CV.

The paired analysis includes all blocks. Raw timings, rates and telemetry
remain private. No major page faults or hardware throttling were recorded.
The predeclared stop criteria included 70 °C, 12% host busy time,
900 MiB RSS, 8 GiB available, 60 s per invocation, swap, throttling,
missing sensors and memory pressure.

**Keep one as the minimum.** CV fell in 8 of 12 pairs and scaled MAD in
11. The primary interval includes zero. CV across invocation medians
rose from 0.432% to 0.534%. Median throughput change was +0.468% in AB
blocks and −0.064% in BA blocks. The extra time was consistent and the
effect on repeatability remains uncertain. Replication across sizes,
NUMA layouts and hosts is needed before changing a production workload.
