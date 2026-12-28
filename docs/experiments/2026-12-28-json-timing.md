# JSON wall and thread timing

The [Linux diagnostic](../../crates/darcbench-modules/examples/json-timing.rs)
asks whether a slower batch of JSON work uses more CPU time on the calling
thread, spends more elapsed time outside that clock, or both. It reuses
`JsonRoundtrip::execute_checked` from [cpu.mixed](../../crates/darcbench-core/src/workloads.rs)
with the same deterministic 64-record input. It runs independently of the
agent. Its output is unsigned, carries no score and cannot qualify a host.
It leaves the workload, calibration and reference profile unchanged.

## Run on a dedicated lab machine

Build from the reviewed source with the pinned toolchain. Keep the compiler,
target, allocator, binary digest and host conditions with the private notes.
A native glibc build can behave differently from a static musl agent. Do not
pool results across builds. The clock check only sleeps for 30 ms.

```bash
cargo build --locked --release -p darcbench-modules --example json-timing
probe=target/release/examples/json-timing
sha256sum "$probe"
"$probe" --check
```

Reserve an idle, dedicated physical Linux host. Use an ordinary account,
review services and cooling, and wait for the host to return to idle after
building. Use a separate window from the [field study](../FIELD-STUDY.md).
The example can occupy one logical CPU. It checks for bare metal, unlikely
production use, one-minute load below 0.7 and a usable CPU clock. It requires
CPU temperature below 80 °C and reported critical margin above 10 °C before
starting. During collection, it checks before and after each repetition for
lost readings, at least 85 °C, at most 5 °C margin, core-only alarms and the
90-second deadline. These checks can miss short peaks or a stalled call.
Remain available to interrupt it. Preserve refusals and partial traces.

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
  thermals outside the two timing windows. Output records the post-sample
  temperature and critical margin. Only a full successful trace gets a
  completion marker. Keep aborted runs for review.

The [analyser](../../scripts/study-json-timing.py) requires the complete
ordered trace. It reports four adjacent B/A minus one differences in
median inner and outer time. A positive value means B took longer.
Order balances first position. Carry-over, warm caches and drift can
still affect pairs. Record all four before interpreting observer overhead.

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

## Checks

```bash
cargo test --locked -p darcbench-modules --example json-timing
python3 -I scripts/test-json-timing.py
```

The Rust tests exercise the complete order with a dummy operation and
lose thermal coverage on the final read. The Python fixtures hold the
wall gap at 20 ms while changing the CPU contribution from zero to 20 ms.
They also cover incomplete evidence, missing clocks and reversing pair order.
