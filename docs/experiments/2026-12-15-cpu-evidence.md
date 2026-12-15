# CPU work accounting and compiler inspection

15 December 2026

## Scope

This is an offline audit of the six signed August records, the source at
`e614bed` and the local RC changes. No workload was run to obtain these
observations. The checks address arithmetic, completeness and generated code.
The sample contains only three machines. It supplies no new calibration,
causal attribution or estimate of the cost of the changes.

## Work behind each rate

For each `cpu.mixed` repetition the verifier obtains the calibrated iteration
count from `context.calibration[metric.key + ".iterations"]`. The permitted
range is 1 through 2²⁴. The worker count is one for a single-thread shape and
`context.threads` for a multi-thread shape. The rate in the reported unit is

```text
iterations × workers × units per iteration × 1000 / duration_ms
```

| Kernel | Units per iteration | Accounting convention |
| --- | ---: | --- |
| SHA-256 | 1 MiB | One digest of a deterministic 1 MiB buffer |
| DEFLATE | 0.5 MiB | Input bytes at compression level 6 |
| JSON | 1 operation | Serialize a 64-record document and parse its pre-encoded equivalent |
| Integer sort | 0.262144 Melem | Refill and sort 262,144 unsigned 64-bit elements |
| Matrix multiplication | 4.194304 MFLOP | 2 × 128³ double-precision operations |

Every worker runs a separate copy of the same job on deterministic inputs.
A common wall-clock interval includes thread creation, launch skew, scratch
allocation, stragglers and joins. There is no start barrier or CPU pinning.
A single-worker multi shape uses the single-worker execution path. The scaling
ratio is the unweighted mean of five multi medians divided by their respective
single medians and the worker count. It is omitted at one worker.

The checked CPU path in version 1.1.1 fails on library errors, worker launch
failure, failed joins, inconsistent worker checksums or a timer that did not
advance. Previously a failed DEFLATE or JSON operation could be skipped while
the full group still received credit. All started workers are joined when
control returns normally. A release panic aborts the process under the
workspace profile. Simulated failed joins test the code path available to
unwinding builds. Checksums can detect disagreement, but the same bad answer
from every worker would pass.

Cancellation is cooperative. Each kernel polls at the start of the iteration
group and then every `ceil(iterations / 8)` iterations, at most eight checks per
worker. Reporting also checks cancellation around repetitions. This places
no strict upper bound on the duration of one iteration, a library call, an
allocation or a scheduler delay. Calibration estimates work from a probe and
the duration target remains approximate. A measured duration below 20 ms is
retained with a validation warning. The patch keeps the workload seed,
operations, work sizing, sample plan and score anchors. Polling, output
barriers and checks can affect timing. Their cost has not been measured.

## Replaying the historical CPU observations

The following IDs are prefixes of `corpus/2026-08/run_*.json`. The target is
200 ms for Quick and 500 ms for Deep. Ranges exclude warm-ups. The residual
subtracts all sample durations, including warm-ups, from module wall time.
It includes calibration, initialization and reporting. It cannot isolate any
one of these costs.

| Run | Profile | Workers | Samples | Measured range in ms | Residual in s | Scaling ratio |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 091150b5 | Deep | 72 | 140 | 290.2–512.9 | 3.22 | 0.283 |
| 50437d01 | Quick | 8 | 60 | 156.4–208.3 | 1.34 | 0.478 |
| 74bbe75a | Deep | 8 | 140 | 406.8–533.0 | 3.22 | 0.526 |
| 80a1e5d0 | Quick | 8 | 60 | 133.5–218.5 | 1.12 | 0.475 |
| 90e392e0 | Deep | 8 | 140 | 426.7–509.9 | 3.19 | 0.476 |
| f63fb2c0 | Quick | 72 | 60 | 142.7–229.1 | 1.18 | 0.254 |

All 600 rates from `cpu.mixed` 1.0.1 reproduce. The largest absolute value
of `recomputed / reported - 1` in a binary64 Python replay was about
3.3 × 10⁻¹⁶. The Rust check allows a relative error of 10⁻¹². The historical
fixture test explicitly checks all 600 rates without retroactively requiring
current sample numbering or metadata.

## Repetition and memory evidence

For completed or degraded CPU 1.1.0/1.1.1 and memory 2.0.1/3.0.0 modules
the verifier replays the declared workload profile, including when a subset
has a Custom publication profile. Quick, ReadOnly, Custom and each Endurance
cycle have one warm-up and five measured repetitions. Standard has two and
seven, Deep three and eleven. WebOnly parameters are two and seven with no
extension. Only Standard and Deep append one equal measured batch when the
initial CV and relative MAD both exceed 0.15. The check reconstructs that
decision, its saved statistics, phase-local indices and outlier labels.
Incomplete modules do not owe a second batch. The full sample intervals of
a completed module must fit within its recorded duration. The latest CPU and
memory versions also supply the intended duration per repetition.

Memory 3.0.0 uses the interval from earliest worker start to latest finish.
For the twelve bandwidth metrics, multiply the per-worker buffer in MiB by
passes, workers and logical streams and divide by elapsed seconds. Copy has
two streams, triad three and the other bandwidth operations one. Cache reads
use the cache buffer. The single dependent-load chain reports elapsed
nanoseconds divided by the total steps (`65,536 × passes`). These
figures describe logical payload and dependent steps. The arithmetic cannot
measure physical memory traffic or prove residency. The verifier checks the
seed, step count, buffer bounds, aggregate plan and pass counts. A diagnostic
memory experiment has a separate context and cannot represent a scored run.

Neither replay addresses selection or dependence in the observations.
See the [adaptive coverage study](2026-12-15-adaptive-coverage.md) for
the limitations of nominal intervals under this rule.

## CPU visibility and SHA-256 eligibility

Linux inventory now distinguishes the thread's allowed CPU IDs from the
effective worker count reported by `available_parallelism`, the cgroup's CPU
time budget and the number of `cpuNN` rows behind aggregate `/proc/stat`.
Physical cores and socket counts require complete topology for the allowed
IDs. SMT here only means there are siblings inside that set. An unknown or
partly inaccessible topology yields no SMT determination. A cpufreq policy,
cache list and frequency reading refer to the first allowed CPU. Its clock
may differ from worker clocks, particularly on mixed-core machines. Nominal
base frequency uses cpufreq's `base_frequency` when exposed. Older bundles
can have an instantaneous value there. New optional fields stay omitted when
absent to preserve historical signatures.

The locked `sha2` 0.10.9 x86 backend checks SHA, SSE2, SSSE3 and SSE4.1
together in `src/sha256/x86.rs`. The AArch64 implementation in
`src/sha256.rs` requires the optional `asm` feature, absent in this workspace.
The new eligibility flag describes these prerequisites under the locked
default configuration. CPU features, custom build flags and actual dispatch
are distinct. The presence of SHA instructions in a binary does not establish
which branch ran in the field. Scaling and frequency observations alone
cannot identify throttling, SMT contention or interference.

### Changes between measurements

CPU 1.2.1 binds the entire `isa_dispatch` map to the workload fingerprint.
For CPU 1.1.1 through 1.2.0, verify the signed fingerprint under its own
contract first. Derive a comparison key with the runtime map only if the
signed context includes all fields and the SHA eligibility check agrees.
This preserves the original document. Kernel flags describe one view of
the machine and cannot fill a missing runtime observation.

In a synthetic four-cycle record, set `ssse3` and
`sha256_acceleration_eligible` to false in the second CPU 1.1.2 attempt.
The prior reader counted zero changed modules. Signature and arithmetic
still verify after re-signing the controlled fixture. The corrected reader
counts one change, withholds CPU and aggregate retention from the
diagnostics, and retains the storage comparison. A separate index test
checks that equal 1.2.0 and 1.2.1 settings match, changed masks conflict
and an absent historical map stays unknown. These are tests of recorded
conditions. They do not establish which instructions a binary executed.

```bash
cargo test --locked -p darcbench-report a_changed_sha_feature
cargo test --locked -p darcbench-agent comparisons_bind_legacy_runtime_flags
```

## Optimized code inspection

The inspected stripped Linux x86-64 release files had these SHA-256 digests.

| Artifact | SHA-256 |
| --- | --- |
| Earlier darcbench | `5f1da7d81bc05c1da1423512935c2d9b073f2cd63776b4a128487d8827ba399b` |
| Earlier darcbench-characterise | `c5d9cadc379126e041266fdd8d122b2517d2065e03d09d7f1b94985066e82c6b` |
| RC darcbench-characterise | `b41414a2b3cd451cbb25c805232df1b1cf8520c911a6e2f08c6f9942fcffb362` |

For the earlier files, locate the workload key method by its returned string
and find its address among the relative relocations from `readelf -rW`.
The execution slot was 40 bytes after the key slot. The five earlier
execution entry points, in the order of the first table, were

| Artifact | SHA | DEFLATE | JSON | Sort | Matrix |
| --- | --- | --- | --- | --- | --- |
| darcbench | 0x4c0660 | 0x4c45c0 | 0x4c4cf0 | 0x4c5340 | 0x4c5470 |
| darcbench-characterise | 0x468b0 | 0x4a850 | 0x4af80 | 0x4b5d0 | 0x4b700 |

All five contained repeated work. Both matrix implementations retained the
three loops. Observing a single central element leaves a future optimizer
room to eliminate other output. The revised code passes the full output
slice through `black_box` on each iteration. This is a best-effort barrier.

A controlled rustc 1.97.1 comparison at optimization level 3 with one codegen
unit found an additional scalar path when the output slice escaped in the
same function as the matrix loop. Passing a fresh mutable slice to a separate
non-inlined product restored the packed loop. Assembly from a library build
using `cargo rustc --release -- --emit=asm` still showed scalar instructions.
Inspect the final ThinLTO-linked artifact when checking the delivered code.
For the RC digest above, the key slot is at 0xbb780 and the checked execution
slot is 48 bytes later. The call at 0x59178 enters the matrix product at
0x4fb80. It has three loop limits of 128, four static packed double multiplies
and four packed adds per unrolled inner body, with no scalar multiply or add.
The caller passes a 16,384-element slice through the barrier and reads the
central cell at offset 0x10200. These counts do not predict elapsed time.

### Reproduction without starting a workload

Use the workspace root and an offline dependency cache. The release build
compiles the diagnostic binary. None of these commands starts it. Addresses
and Rust trait-table layouts are specific to the recorded digests and can
change after relinking.

```sh
cargo test --offline --locked -j 2 -p darcbench-core --lib -- \
    cpu_mixed::tests::worker_ cpu_mixed::tests::manifest_is_well_formed \
    workloads::tests::cooperative_cancellation harness::tests::
cargo test --offline --locked -j 2 -p darcbench-inventory --lib -- \
    cpu::tests::sparse_affinity cpu::tests::an_unreadable cpu::tests::frequency_follows \
    cpu::tests::cache_size_parsing cpu::tests::cpu_list_counting
cargo test --offline --locked -j 2 -p darcbench-report --lib -- \
    evidence::tests validate::tests::every_historical reliability::tests::all_historical
cargo build --offline --locked --release -j 2 --bin darcbench-characterise
file=target/release/darcbench-characterise
sha256sum "$file"
readelf -rW "$file" | grep -E 'bb780|bb7b0'
objdump -d -Mintel --no-show-raw-insn --start-address=0x590e0 --stop-address=0x591fc "$file"
objdump -d -Mintel --no-show-raw-insn --start-address=0x4fb80 --stop-address=0x4fcb3 "$file"
```
