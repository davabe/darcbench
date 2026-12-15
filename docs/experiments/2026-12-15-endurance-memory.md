# Endurance evidence and peak memory

15 December 2026 · Offline replay and disposable Linux guests

## Decision

Include retained evidence in every cycling plan. Reuse the allocation for
individual workloads, reserve memory for collected results and check again
before every pass. Preserve every sample, including incomplete work in the
signed event prefix. The original evidence remains in memory if saving fails.

The previous forecast for one CPU worker was 20 MiB at two minutes, one hour
and 24 hours. A single measured pass in the guest produced about 40 KiB of
events. At 5,400 projected passes the event bytes alone would occupy over
200 MiB. A 64 MiB cgroup previously passed this preview.

## Experiment

The hypothesis was that finalisation dominated the memory cost of a long
session. We separated two changes and kept the scorer and workloads fixed.

| Arm | Git tree | Implementation |
|---|---|---|
| A | `5f5fb6cb32abbcbab0bb8dbee9337c227a140335` | Clone module history and materialise the whole canonical JSON tree |
| B | `ff0dcf092a0dc629276f103efd52e168e6da1b37` | Canonicalise one module at a time, keep the complete Ed25519 message |
| C | `ec08f7318879f39d59befcc9ae8f3dba970b65c8` | Move results into the bundle, release working telemetry, stream pretty JSON and release the log copy after durable commit |

The first fixture uses a completed one-worker CPU pass from a controlled
quota-change experiment. The second uses a complete pass from a 196.14 s
guest run of CPU, memory and storage. The latter finished two passes with
66 metrics, 630 events and five degraded module results. QEMU TCG, two
emulated CPUs, a tmpfs scratch directory and no external network make this
useful for studying evidence handling. They preclude hardware comparisons.

For each fixture, extract the events from the first selected `module.queued`
up to the next pass. Include every warm-up, measured sample, result,
telemetry tick, warning and heartbeat. Repeat that pass in a release-mode
Rust test process. Reassign sequence numbers and cycle indices, retain
snapshots and completed results, recompute provisional scores and take
telemetry windows at cycle boundaries. Call the agent's ordinary finaliser
including the HTML report, private directory commit and SQLite indexing.
Independently verify the signature and recalculated score. These repetitions
are synthetic. They measure the cost of processing records and cannot be
used to estimate server speed, long-term stability or the likelihood of
thermal throttling.

One fresh native x86-64 process per trial, Rust 1.97.1, one test thread,
fixed affinity to logical CPU 14, nice level 10, 512 MiB address space
limit, 90 CPU seconds and 120 wall seconds. The harness also stopped a
trial above 235 MiB observed RSS. No paired trial hit a limit. Read Linux
`VmHWM` immediately after closing the run. The reported peak includes
process start and fixture parsing. The replay and close clocks exclude
process start, fixture preparation and the last independent verification.
Output uses temporary directories on the development filesystem.
No physical benchmark profile was run on the host.

Each workload used six blocks, one per permutation of A, B and C. The
workload order alternated between blocks. For each row below, report the
median in each arm and the median of the six paired percentage changes
`100 × (C / A − 1)`. Brackets show the sample range. These are descriptive
statistics from one host. Concurrent builds, scheduling and filesystem
activity can affect elapsed time.

| Evidence replay | Measure | A | B | C | Paired change, C vs A |
|---|---|---:|---:|---:|---:|
| 192 CPU passes | Peak MiB | 60.48 | 31.78 | 27.00 | −55.23% [−55.37, −54.43] |
| | Replay ms | 231.97 | 233.56 | 237.69 | +2.32% [−0.69, +5.50] |
| | Close ms | 362.73 | 267.92 | 264.78 | −27.91% [−31.19, −25.04] |
| | Combined ms | 591.57 | 500.01 | 504.32 | −15.89% [−18.54, −13.22] |
| 96 mixed passes | Peak MiB | 122.29 | 64.11 | 46.08 | −62.40% [−62.92, −62.25] |
| | Replay ms | 582.62 | 587.54 | 598.21 | +1.05% [−1.47, +3.57] |
| | Close ms | 757.25 | 501.79 | 483.88 | −36.11% [−39.57, −34.30] |
| | Combined ms | 1342.67 | 1088.94 | 1083.64 | −20.22% [−22.12, −18.47] |

Recompute these summaries with `python3 scripts/study-endurance-memory.py`
using the [36 process measurements](data/endurance-replay.csv). Each arm
processed 14,979 events in the CPU case and 31,203 in the mixed case. The
final in-memory stream buffer in C is empty because the complete log has
been durably written. The separate bounded replay queue remains available.
The Rust tests also compare the exact signing payload, signature, digest
and disk encoding against the original algorithms. The signed August
corpus and six local NUMA run logs passed verification.

## Admission estimates

The model in [evidence_cost.rs](../../crates/darcbench-agent/src/evidence_cost.rs)
budgets a separate event stream, compact result, replay queue and telemetry
series. The table compares observations from the fixtures with the
original allowance per pass. Logged sizes exclude telemetry in these columns.

| Component | Events KiB observed | Stream KiB budget | Compact KiB observed | Compact KiB budget | Slots budget |
|---|---:|---:|---:|---:|---:|
| CPU | 31.8–32.2 | 40 | 9.8–10.0 | 16 | 80 |
| Memory | 42.8 | 56 | 13.0 | 24 | 112 |
| Storage | 35.4 | 72 | 16.2 | 40 | 96 |

CPU 1.2.0 and memory 3.1.0 add signed calibration traces. Their compact
result allowances rise to 48 and 64 KiB per pass respectively, including
about 3 KiB per shape for up to 25 batches of three timers. The original
measurements above predate this change.

The initial log allowance was 1 KiB per second. With raw process clocks,
a synthetic tick with thermal, pressure, I/O and cgroup fields occupied
1,057 bytes on x86-64. The planner now reserves 1,536 bytes per tick
including a share of heartbeat traffic. This adds 512 bytes of output and
1,024 bytes of stream memory per tick, about 42 and 84 MiB respectively
for a 24-hour estimate. A memory-backed results mount can increase the
peak further. Keep one KiB per snapshot in memory and a heartbeat every
ten seconds in the queue estimate. Reserve
two stream lengths for vector growth and four compact result lengths for
structured evidence, canonical encoding and reports. Add 2 KiB per occupied
replay slot up to 4,096 slots and 2 MiB fixed overhead. The initial planner
added this allowance to the largest workload's estimated memory demand.
The [follow-up study](2026-12-15-agent-boundaries.md#evidence-on-separate-filesystems)
also reserves resident output when the results mount is memory-backed or
unknown. Use the larger of work buffers and resident output because the
files are written after the workloads release their buffers. The planner keeps
the 60% aggregate limit, the independent 25% RAM limit and the original
duration and logical write budgets. Large estimates can reduce the memory
working set before the first pass. The agent freezes it for the run and
records its size for comparison.

These conservative factors are engineering allowances. They do not prove
an upper bound for every allocator, warning string, inventory, subscriber,
mount or telemetry source. Actual stream growth above the estimate increases
the next reservation. Check both original and live memory, including
cgroup headroom, and free space before opening another cycle. The workload
also retains its own live check. A refusal preserves the evidence already
collected and marks the run interrupted.

## Guest checks

Compare the static x86-64 agent before the changes (tree A) and after
planning and live checks (tree `363a3d38f627aeb42604d6f7a6ce117e40f0d751`).
Run `doctor --profile endurance --duration-minutes N --json` inside an
offline Linux 6.8.0-155 guest. Use UID 1000, no capabilities, cgroup v2,
`cpu.max=100000 100000`, `memory.swap.max=0` and a 5 GiB tmpfs. Cross
five memory limits with three durations and three selections. A dash
in the modules column means the default CPU, memory and storage set.

| Minutes | Modules | Limits admitted before (MiB) | Limits admitted after (MiB) |
|---:|---|---|---|
| 2 | `cpu.mixed` | 64, 128, 256, 1024, 4096 | 64, 128, 256, 1024, 4096 |
| 60 | `cpu.mixed` | 64, 128, 256, 1024, 4096 | 256, 1024, 4096 |
| 1440 | `cpu.mixed` | 64, 128, 256, 1024, 4096 | 4096 |
| 2 | `memory.bandwidth` | 64, 128, 256, 1024, 4096 | 64, 128, 256, 1024, 4096 |
| 60 | `memory.bandwidth` | 64, 128, 256, 1024, 4096 | 128, 256, 1024, 4096 |
| 1440 | `memory.bandwidth` | 64, 128, 256, 1024, 4096 | 4096 |
| 2, 60, 1440 | — | 4096 | 4096 |

Across the 45 previews, 11 additional plans were refused. Estimated duration
and logical write volume stayed equal in every pair. Live headroom includes
the test driver and can be smaller than the configured limit. The 15 day-long
previews also warned of possible size limits on private upload and offline
batch processing. They did not initiate a transfer. No 24-hour run was
attempted. A conservative refusal does not establish that a specific plan
would have exhausted memory.

In a separate two-minute CPU run, reduce the guest memory limit from 128 to
48 MiB about two seconds after the first module starts, with swap disabled.
Both versions returned 130 and saved an invalid signed result. The earlier
version started a seventh attempt and failed its live allocation check
after six passes. The new one stopped between passes after three completed
attempts. Their logs contained 492 and 246 events respectively. Both passed
signature, score and event consistency checks and both reported zero
cgroup OOM kills. The exact cycle of interruption depends on transient
headroom. This verifies the stop path without establishing a timing guarantee.

## One-pass admission

A short run also retains an event stream and writes signed results. The
single-pass preview used to omit these costs. Repeat the following in an
isolated guest with a fresh private tmpfs state directory for each capacity.
Give it a 2 GiB reserve plus 512, 1,024, 1,536, 2,048, 3,072, 4,096 or
8,192 KiB. Use an unprivileged account. Run `doctor --modules cpu.mixed`
with Quick and Standard parameters at each size. No timed workload is
required. Discard the setup pilot that failed to establish a valid state
directory before the capacity check.

| Profile | Previously admitted | Now admitted | Earlier estimated peak bytes | New estimated peak bytes |
| --- | ---: | ---: | ---: | ---: |
| Quick | 7/7 | 4/7 | 25,165,824 | 27,813,888 |
| Standard | 7/7 | 3/7 | 25,165,824 | 28,794,880 |

The extra memory is an estimate for retained evidence. It does not
represent a measured increase in consumption. The independent output
allowance includes a fixed 1 MiB plus the projected stream, saved JSON
and report payload. Quick first passed at 2,048 KiB extra and Standard
at 3,072 KiB. Each new refusal reported `storage.results_space`.
The plan scales with potential extensions and includes room for bounded
pgbench traces. Concurrent changes, unusually long runs and filesystem
overheads can still defeat the estimates.
