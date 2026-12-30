# JSON wall and thread timing

The [Linux diagnostic](../../crates/darcbench-modules/examples/json-timing.rs)
asks whether a slower batch of JSON work uses more CPU time on the calling
thread, spends more elapsed time outside that clock, or both. It reuses
`JsonRoundtrip::execute_checked` from [cpu.mixed](../../crates/darcbench-core/src/workloads.rs)
with the same deterministic 64-record input. It runs independently of the
agent. Its output is unsigned, carries no score and cannot qualify a host.

The current trace (`darcbench.json-timing/3`) uses `cpu.mixed` 4.0.0.
Each batch uses a fixed output buffer. Each operation serialises the full
document and parses all records on the worker stack. The memory readings
help detect renewed page faults and resident growth such as those seen
when the old output buffer repeatedly doubled under Zig's SmpAllocator.
The analyser accepts historical `/1` traces only with `cpu.mixed` 1.2.1
and omits memory summaries for them. Historical `/2` traces carry CPU
2.0.0, 3.0.0 or 4.0.0 and include memory but lack the extra clock readings.
Each trace must use one schema and workload version. Keep the results separate.

## Run on a dedicated lab machine

To reproduce allocator behaviour, build on x86-64 Linux with the agent's
[pinned Rust and Zig toolchain](../../scripts/build-static.sh). Choose
`aarch64-unknown-linux-musl` for an Arm64 lab host. A native glibc build
can behave differently. Keep the compiler, target, allocator, binary digest
and host conditions with the private notes. Do not pool results across builds.

```bash
target=x86_64-unknown-linux-musl
scripts/build-static.sh --json-timing --target "$target"
probe="target/$target/release/examples/json-timing"
sha256sum "$probe"
```

On the matching lab host, set `probe` to the verified binary's path and run
`"$probe" --check`. The clock check times a 30 ms sleep.

Reserve an idle, dedicated physical Linux host. Use an ordinary account,
review services and cooling, and wait for the host to return to idle after
building. Use a separate window from the [field study](../FIELD-STUDY.md).
The example can occupy one logical CPU. It checks for bare metal, unlikely
production use, one-minute load below 0.7 and a usable CPU clock. It requires
CPU temperature below 80 °C and reported critical margin above 10 °C before
starting. During collection, it checks before and after each repetition for
lost readings, at least 85 °C, at most 5 °C margin, core-only alarms and the
90-second deadline. If the host has Linux MD arrays, the initial checks
require known, idle and non-degraded arrays. The probe checks those arrays
before and after each repetition. A failed check withholds the completion
marker, including if the last repetition already ended.

Before and after **every** repetition, including warm-ups, the lab requires
at least 512 MiB of available memory after host and cgroup limits. It stops
if process RSS reaches 256 MiB or rises by 128 MiB above the reading before
the very first warm-up. Missing RSS or unknown headroom also stops the run.
These conservative lab limits allow for one more 2,048-operation interval
between checks. For example, growth of 11 resident 4 KiB pages per operation
would add 88 MiB in one interval and trigger the growth check after two.
The checks cannot enforce a hard memory cap, catch short peaks or interrupt
a stalled call. Remain available to interrupt it. Keep refusals and partial
traces private, including the last row if a post-sample check failed.

```bash
set -eu
umask 077
lab=$(mktemp -d "$HOME/json-lab-XXXXXXXX")
timeout 100s "$probe" --collect > "$lab/trace.ndjson"
python3 -I scripts/study-json-timing.py "$lab/trace.ndjson" > "$lab/analysis.json"
cat "$lab/analysis.json"
```

## Design and interpretation

One process runs eight consecutive batches in ABBA BAAB order. Each has
two warm-ups and seven measured repetitions. Each repetition fixes work
at 2,048 operations. Calibration, other workloads and the agent's background
tasks are absent. This changes the execution context. Failure to reproduce
a shift cannot establish its absence in the normal agent.

* A times the work with a monotonic wall clock.
* B also brackets the work with CLOCK_THREAD_CPUTIME_ID. It takes scheduler
  and frequency snapshots outside the inner wall interval. The outer window
  includes both snapshots. Changes in voluntary and involuntary context
  switches and migrations cover that wider interval. Missing or reset
  counters remain null. Frequency readings are endpoint hints from
  scaling_cur_freq on the most recently reported logical CPU. They are
  neither sustained frequency measurements nor proof of a migration.
* Both arms check the checksum, retain the original sequence and sample
  thermals and memory outside all timing windows. Output records the
  post-sample temperature and critical margin. Only a full successful trace gets a
  completion marker. Keep aborted runs for review.

The [analyser](../../scripts/study-json-timing.py) requires the complete
ordered trace. It reports four adjacent B/A minus one differences in
median inner time and full window time. A positive value means B took longer.
Order balances first position. Carry-over, warm caches and drift can
still affect pairs. Record all four before interpreting observer overhead.

### Memory readings

For each repetition, `minor_faults` is the change in field 10 of
`/proc/thread-self/stat` on the calling thread. The readings bracket the
outer window, so observer activity can contribute, including the scheduler
and frequency probes in B. A missing or decreasing counter yields null.
`rss_start_kib` and `rss_end_kib` come from process-wide `VmRSS` in
`/proc/self/status`. These are approximate snapshots. A minor fault need
not leave an additional page resident.

Each batch's `memory` summary uses the seven measured repetitions only.
`minor_faults_per_operation` divides their total faults by 14,336 operations.
It is null whenever `missing_minor_faults` is nonzero. A reported zero means
all seven deltas were observed and zero. `rss_change_kib` subtracts the first
start from the final end and can be negative. `max_sampled_rss_kib` is the
largest of the fourteen endpoints. Investigate sustained faults alongside
rising RSS on the same build and allocator. A low count alone cannot establish
that the allocator released memory.

### Thread time

For each B batch, sort the seven measured wall times. Select the largest
relative gap with at least two samples on each side, breaking ties at the
first split. The gap is (longer − shorter) / longer, equivalent to the
relative rate gap at fixed work. Count crossings in the original order.
For a positive gap, compare mean time in the slower and faster groups.
All seven contribute. The reported contrast is in milliseconds per repetition.

    difference in elapsed time = difference in thread CPU time + residual

A missing, zero or out-of-window CPU delta withholds the whole batch
contrast. The wall interval includes the two thread clock reads, and
clock accounting has finite precision. The residual includes waits,
preemption and timing error. A larger CPU term warrants investigating
frequency, memory allocation or instruction costs. A larger residual
warrants checking scheduling and contention. Neither identifies a cause.
A split chosen from the data is exploratory even if it looks large.
Repeat independently before changing a measurement policy.

Each B batch includes `diagnostic.clock_excess`, even without a split.
`observed` counts available thread deltas, including `zero`. `above_wall`
counts deltas larger than their own inner wall interval. `above_window`
counts the subset also larger than the outer interval. The median and
maximum in nanoseconds use only positive overruns. `max_excess_ppm` is
the maximum of each positive overrun divided by its own wall duration,
times one million. These three magnitudes are null when no overrun was
observed. Equality with the inner clock remains valid. Even a single
nanosecond above that clock withholds the contrast for the entire batch.

### Comparing clocks

In schema `/3`, B takes two additional pairs of readings. From the outside
in, the intervals are the full `window_ns` including snapshots, monotonic
`outer_ns`, `raw_ns`, monotonic `wall_ns` and the thread CPU interval.
The A control records null for both extra durations. A missing, reset or
zero raw delta produces null. Older traces have no clock bracket.

[Rust Instant](https://doc.rust-lang.org/std/time/struct.Instant.html)
uses the monotonic clock on Linux. The
[Linux clock definitions](https://man7.org/linux/man-pages/man2/clock_gettime.2.html)
distinguish CLOCK_MONOTONIC, which can reflect frequency corrections,
from CLOCK_MONOTONIC_RAW, which excludes those adjustments. The raw reads
occur between the monotonic pairs. Their duration in nanoseconds may still
exceed both monotonic durations or fall below both.

`diagnostic.clock_bracket` counts the available raw intervals, positive CPU
deltas and observations with both (`paired`). `cpu_above_outer` uses the
positive CPU deltas. `cpu_above_raw` and `cpu_above_wall_within_raw` use
the paired subset. The latter counts cases with wall < CPU ≤ raw.
`raw_above_outer` and `raw_below_wall` use all available raw readings.
For each available raw interval, compute (monotonic − raw) / raw × 1,000,000
twice, once for each monotonic pair. The two fields ending in `_ppm` are
medians of those signed differences. Both are null without raw readings.
Read order, preemption and clock rate all matter. These observations cannot
identify a cause or justify changing a recorded time. Only the original
inner wall gate controls the CPU contrast. The raw comparison has no effect
on any agent workload or score.

## Checks

```bash
cargo test --locked -p darcbench-modules --example json-timing
python3 -I scripts/test-json-timing.py
```

The Rust tests use a dummy operation to check complete order, thermal loss
on the final read, memory refusals and cumulative growth during warm-ups.
The Python fixtures test schema separation, unavailable and zero faults,
signed RSS changes and rejection of unsafe traces. They also hold the wall
gap at 20 ms while changing the CPU contribution from zero to 20 ms.
