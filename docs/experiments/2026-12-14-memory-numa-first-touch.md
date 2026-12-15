# Memory NUMA first-touch experiment — 2026-12-14

## Question

Does parallel first-touch preparation remove the systematic single-node
placement of `memory.bandwidth` on a two-socket host without contaminating the
single-thread shapes?

The primary checks were random-access latency, within-run CV, and between-run
spread. Score changes were not a target: `dbs/0.2.0-dev` is uncalibrated and the
explicit module selection makes every run a custom profile.

## Host and controls

- Dual-socket x86-64 Linux with two NUMA nodes, Rust 1.97.1 and LLVM 22.1.6.
- Dynamic frequency scaling, unpinned threads, no finite cgroup CPU or memory limit.
- Only `memory.bandwidth`, Quick parameters and five measured repetitions.
- No deliberate network or storage workload. The machine was not reserved
  exclusively for the experiment. All raw evidence remains private.
- The identifiers below refer to intermediate lab builds. The current
  workload has since changed. Do not use these builds for calibration.

## Variants

| Variant | Source commit | Workload | Binary SHA-256 | First-touch policy |
|---|---|---|---|---|
| A | `6c86e12` | 1.1.0 | `4b151dfb77aed8918fee1d585b6aa071fc7e0aa64612b37dacb03c19b1302b41` | all states on coordinator |
| B | `5b0a2a4` | 2.0.0 | `128b773a79b06fe67de485b12b7866749e4fd67d0811725353d75dce9f293e90` | every state on a short-lived preparation worker |
| C | `78f0d65` | 2.0.1 | `3adec494cd26e0a029b6c78df27748b78cdc90a4cce6c499cae6f20975f4062c` | single on coordinator; multi prepared in parallel |

A and B used the planned ABBA order `A1, B1, B2, A2`. C was a diagnostic
follow-up (`C1, C2`) after B exposed a single-thread placement defect. C is
therefore not a fully counterbalanced third arm.

## Results

For each metric take the geometric mean of the two runs per variant.
Compare C with each control by ratio. For latency, lower is better.
The table reports dimensionless changes without private throughput levels.

| Metric | C/A | C/B |
|---|---:|---:|
| Sequential read single | 0.827 | 0.874 |
| Sequential write single | 1.893 | 1.006 |
| Sequential copy single | 0.987 | 0.959 |
| Triad single | 1.687 | 1.049 |
| Random read single | 1.031 | 1.005 |
| Cache read single | 0.992 | 1.001 |
| Random latency single | 1.010 | 0.805 |
| Sequential read multi | 4.259 | 1.206 |
| Sequential write multi | 1.058 | 1.032 |
| Sequential copy multi | 0.596 | 0.644 |
| Triad multi | 0.864 | 0.677 |
| Random read multi | 0.885 | 1.027 |
| Cache read multi | 1.126 | 1.211 |

Run-level instability was present in every arm. The small sample,
background activity and non-randomised follow-up limit interpretation.

## Finding

B contained a real topology bug. It prepared a single-thread buffer on a
short-lived helper, then measured it on the coordinator. On NUMA, those threads
can run on different nodes. The latency span was 1.47× for B and
1.006× for C. The 2.0.1 correction keeps the single-worker buffer on
the coordinator during preparation and measurement.

Parallel multi-thread first-touch is not yet validated as a reproducible
measurement policy. It materially changes results in opposite directions:
sequential read rises 4.26x over A while copy falls to 0.60x and triad to
0.86x. Preparation workers also exit before newly spawned measurement workers
consume their states, so there is no persistent worker-to-allocation affinity.
The current result honestly describes an unpinned default-policy workload, but
it is not sufficient evidence for hardware-limit claims or calibration.

## Follow-up

The [paired worker study](2026-12-15-memory-workers.md) covers the
persistent-worker comparison for copy. Explicit placement and multi-host
replication remain open. The original follow-up plan was as follows.

1. Add an experimental persistent-worker harness that prepares and measures a
   state on the same worker without placing setup inside timed regions.
2. Compare current, persistent-worker and explicit per-node variants using a
   randomized or counterbalanced design with at least 10 paired blocks.
3. Record worker CPU and NUMA node at preparation and measurement boundaries.
4. Introduce a thermal restart criterion and reject blocks with excessive
   external CPU pressure before analysis.
5. Keep 2.0.x results out of the 3.x reference campaign. Any change in
   first-touch policy needs a separate workload comparison.
