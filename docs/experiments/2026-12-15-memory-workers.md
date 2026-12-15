# Worker lifetime in a two-socket memory copy diagnostic

15 December 2026. Engineering experiment on a single host. No score.

## Decision

Retain fresh workers in the production agent. Keep the persistent pair in
the optional Linux diagnostic to study placement. Reusing workers reduced
the primary measure of variation in nine of twelve pairs. The change also
shifted the measured quantity, gave mixed results for robust dispersion and
increased wall time in nine pairs. The slowest reversal cost 42.57% of
throughput. These data cannot prescribe a NUMA policy for other servers.

## Question and baseline

Do workers that prepare their own buffers and keep them through calibration
and repetitions yield less variation than fresh unpinned teams? Separate
preparation and execution teams can reach the same pages from different
CPUs. [The first-touch study](2026-12-14-memory-numa-first-touch.md)
found large shifts with different directions across operations.

A standalone Standard run of `sequential_copy.multi` had a sample CV
above 40% with scaled relative MAD below 15%. This observation motivated
the experiment and was excluded from the paired design along with the
16 MiB safety pilots.

## Method

- A dual-socket Linux machine with two NUMA nodes, dynamic frequency
  scaling and transparent huge pages set to madvise. Allow one logical CPU
  per socket. Neither worker was individually pinned. SMT siblings remained
  unreserved.
- One release build of `darcbench-characterise`, rustc 1.97.1, Linux GNU.
  The experimental source archive was made from the working tree based
  on `e614bed1d67f33d979c2171b608f39e9b5e30b25`. The binary SHA-256 was
  `a58c449da95551a2618d695b9f604fd7d89700b5c3f00321cd0c351ec9c3a21c`.
  The later informational band warning was absent in both arms.
- A uses the default fresh teams. B reuses two workers, each preparing
  and operating on its own buffers. Both use the same copy kernel and
  elapsed interval from earliest worker start to latest finish. A pass
  accounts for 96 MiB read and 96 MiB written per worker, 384 MiB of
  useful traffic in total. This accounting does not measure DRAM bus traffic.
- Twelve paired blocks, six AB and six BA. Shuffle `["AB", "BA"] * 6`
  with Python `random.Random(20261216)`. Pause 1.5 s after each arm.
  Calibrate each invocation to 300 ms. Keep two warm-ups and seven measured
  repetitions, allowing the normal one-time extension. The minimum pass
  count was one in both arms.
- The operator wrapper used nice 10, a 55 s CPU soft limit, a 60 s wall
  limit, a 900 MiB RSS ceiling and a 1.5 GiB address space ceiling. Require
  package temperature below 60 °C before starting. Monitor package heat,
  host load, memory pressure, available memory, swap and throttling.
  Stop for missing readings, 70 °C, host busy over 12%, available memory
  below 8 GiB, full memory PSI over 3%, swap activity or throttling.
  These additional limits were specific to this experiment.
- The primary estimand was the median paired change in within-run sample
  CV in percentage points. Each block has one vote. Secondary outcomes
  are the paired change in scaled relative MAD, throughput ratio and wall
  time ratio. For each outcome resample the 12 **pairs** with replacement
  20,000 times using the same RNG seed, then take the 2.5th and 97.5th
  inclusive percentiles of the bootstrap medians. These exploratory
  intervals do not capture cross-host variability or serial dependence
  between blocks.

For a repeat on an authorized, monitored development host, choose two
appropriate CPUs and adapt the safeguards to that host. Use a private
empty directory per arm. The argument list for A was

```sh
darcbench-characterise --profile standard --label b01-A \
  --memory-metric sequential_copy.multi --memory-working-set-mib 96 \
  --memory-min-passes 1 --memory-seed 42 >b01-A.csv 2>b01-A.ndjson
```

For B add `--memory-persistent-workers` and use the corresponding label and
output names. The [characterisation runbook](../CHARACTERISATION-RUNBOOK.md)
describes the tool's scope. The agent's production preflight continues to
apply to all agent benchmarks.

## Results

| Statistic | A median | B median | Paired effect | Exploratory 95% interval |
|---|---:|---:|---:|---:|
| Within-run CV | 37.15% | 6.17% | −27.97 pp | [−31.90, −0.22] pp |
| Scaled relative MAD | 1.36% | 2.50% | +1.18 pp | [−0.55, +1.73] pp |
| Median rate | withheld | withheld | +112.39% | [+0.81, +116.12]% |
| Wall time | withheld | withheld | +7.06% | [−0.07, +47.74]% |

Pair effects are medians of differences or changes within blocks. The
marginal medians in the first two columns generally do not reproduce them.
Across the 12 run medians, the CV was 39.64% in A and 12.65% in B. The
median paired rate change was +58.20% for AB and +114.75% for BA. Two
pairs lost rate. The median paired CV differences were −31.40 pp for AB
and −21.81 pp for BA.

The pair order was `AB BA AB AB BA BA AB AB AB BA BA BA`.
Each rate is the median of seven measured repetitions. All 12 blocks
are included in the aggregate estimates, including the negative changes.
All 168 measured values and 48 warm-ups were retained privately. Multiplying each
rate by its elapsed time recovered the expected useful MiB to a relative
tolerance of 1e−12. No arm activated a second batch. Five A series showed
repeated switches. See the [rule sensitivity study](2026-12-15-band-sensitivity.md)
for a separate simulation and replay.

The safety monitor saw no package throttle increments or child major
faults. Its sampling interval cannot exclude short interference.

## Limits and next experiment

A calibrated 14–34 passes and B calibrated 15–34. Worker lifetime can
change scheduling, synchronization, initial page placement, calibration
and the subsequent address locality together. We did not measure page
residency, memory-controller counters or exclusive cores. Check fixed
work across both arms and compare same-node with cross-node placements
on several hosts before proposing a versioned change. Treat this result
as a reason to disclose sensitivity to placement. It does not justify
selecting the faster observation or attributing differences to a provider.
