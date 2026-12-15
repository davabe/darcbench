# Verifying long event logs

15 December 2026 · Linux x86-64 · Offline, synthetic replay

## Decision

Keep incremental CLI verification. It cuts peak resident memory in all
32 pairs. The largest fixture saved about 61 MiB. Effects on elapsed time
depend on fixture size and are small relative to the observed spread.
These measurements concern the local verifier. They cannot establish
workload performance or the memory use of a live run or SSE replay.

## Integrity before speed

The previous reader accepted a freshly signed log with an omitted CPU
sample, an incorrect attempt position or a cycle window excluding observed
ticks. A digest detects changes after signing. It cannot establish agreement
between two accounts of a measurement signed together. The
[contract](../REALTIME-PROTOCOL.md#checking-a-current-attempt) now checks
the two representations independently. Re-signing each mutation in the
[tests](../../crates/darcbench-report/src/event_log.rs) isolates those checks
from authentication failures.

Across 50 recorded current guest runs we inspected 96 attempts, 4,607
observations and 3,130 telemetry events. Sampling and emission use separate
locks. One tick can be pending emission. One cancelled attempt in the
initial clock audit had a duration 0.148 ms longer than the difference
of the two integer envelope clocks. Allow one millisecond for truncation.
The release-mode verifier reproduced the scores, signatures, evidence and
event checks for all 52 recorded pairs, including two earlier agent runs,
24 cancelled and one failed. Successful verification of a cancellation
leaves the performance verdict invalid.

## Experiment

The hypothesis was that retaining every parsed envelope and both raw files
dominated peak verifier memory as cycle count grew. Compare two builds
with the same stream semantics on identical inputs.

| Arm | Git tree | Implementation |
|---|---|---|
| A | `faaee46cb30bfd1f678c4a673f94c6c052a343f8` | Whole event file and typed log, formatted JSON for byte count |
| B | `3d11ead60ac62ea1d0c4ac31f727ae1aaacc76c2` | Buffered reader, one attempt, telemetry history, shared byte counter |

Build each with Rust 1.97.1 and `cargo build --release --locked -p darcbench-agent`.
Use the report tests' `endurance_bundle(n)` with the storage entry removed
from both the plan and results. Retain the CPU and memory fixtures with
their 23 series per cycle. Use a 120-minute target and a duration equal
to the sum of the ceiling of each attempt duration in milliseconds.
Mark each module's context with `test_only` set to
`synthetic verification fixture, never publish`. Generate a fresh test
signature on the same inputs for a pair of builds, using
`signed_stream(b, &[preflight()], |_| {})` on the newer tree. Write
`serde_json::to_vec_pretty(&bundle)` and the returned log to separate
files in a private test directory. Keep the same files for every trial.
The inputs have empty telemetry windows, one warm-up and five measured
observations per series, 148 events per cycle and five run events.
Timestamps, keys and identities can differ between generated fixtures.
Never upload them.

For each input, invoke `darcbench verify bundle.json --events events.ndjson --json`
on the two builds in order `ABBA BAAB BAAB ABBA`. Use a new process
each time. Hash both inputs and the binary before launch. This is a
warm-cache experiment. Bind each child to logical CPU 14 at nice level
12 with a 640 MiB address space limit, 75 CPU seconds and a 90 second
wall timeout. Capture maximum RSS in KiB with GNU time. Time the whole
invocation, including the wrapper, from Python's monotonic clock with
a process file descriptor and a blocking poll for exit. Require identical
stdout bytes, successful evidence and event checks, and exit zero. The
two builds also gave identical output on 16 wire cases covering framing,
extra fields, mutations and missing or additional records.

A pilot and the first 64-trial series used Python 3.12's timed
`Popen.wait`, which polls at intervals up to 50 ms. Recorded wall times
clustered around the polling intervals. We retained that series privately
and repeated **every** trial using the exit notification. The first series
also found a 70.18% median RSS reduction at 256 cycles.

## Results

Each cell gives the median of eight trials per arm or the median and
[min, max] of eight adjacent paired changes `100 × (B/A − 1)`.
The paired median need not equal the change between medians. Ranges
describe one host and session. The blocks share CPU, page cache and
scheduler state, so they do not give independent population intervals.

| Cycles | Events | Peak MiB A → B | Paired RSS change | Wall ms A → B | Paired time change |
|---:|---:|---:|---:|---:|---:|
| 2 | 301 | 8.44 → 7.88 | −6.67% [−6.67, −6.67] | 13.15 → 13.49 | +0.03% [−3.45, +22.97] |
| 32 | 4,741 | 17.44 → 9.23 | −47.08% [−47.09, −45.32] | 92.71 → 93.12 | +0.96% [−3.20, +4.06] |
| 128 | 18,949 | 47.54 → 14.91 | −68.65% [−69.27, −67.68] | 352.75 → 352.77 | −0.05% [−4.17, +2.24] |
| 256 | 37,893 | 86.86 → 25.83 | −70.27% [−70.35, −69.99] | 710.81 → 700.75 | −1.22% [−3.88, −0.81] |

Run `python3 -I scripts/study-event-replay.py` to reproduce the table from
[all 64 repeated observations](data/event-replay.csv). The largest case had
10,942,587 bundle bytes and 18,608,269 log bytes. Verification still needs
the typed bundle, signature payload, largest line, telemetry and current
attempt. Very large bundles can still exhaust memory.

## Live score projections

A second experiment used the same synthetic input bundles to measure
the observer's cost in Endurance. The original agent calculated
retention and rebuilt metric series from all attempts whenever one
module completed. Only finalisation publishes retention. Our hypothesis
was that tracking the latest complete cycle would cut the cost of
projecting every provisional event by at least 25% at 128 and 256 cycles
without changing any emitted score.

The [release example](../../crates/darcbench-scoring/examples/provisional.rs)
times the production projection after parsing, model selection and output
allocation. A recomputes the full prefix. B tracks cycle membership and
calls the same model on the selected cycle. Serialize after timing and
compare all output bytes with A. Initial control measurements before
adding B were 0.141, 9.391, 109.863 and 430.327 ms respectively. All
four projection hashes from the paired executable matched those
initial outputs.

Use the same Rust and host as above. Build both paths into one executable.
The measured SHA-256 was
`987fc5df88e2b6a166e8ccff94c98a151bd612655597b30179424d2e88493188`.
Put the inputs in `fixtures-{2,32,128,256}/bundle.json` under one directory.
The wrappers below pin the example and its driver to logical CPU 14.
Use a CPU allowed by the local operator. The driver runs one warm-up pair
then eight measured pairs per size in the order used above. The 85-second
wall timeout applies to each invocation.

```bash
cargo build --locked --release -p darcbench-scoring --example provisional
taskset -c 14 nice -n 12 prlimit --as=671088640 --cpu=75 \
    python3 -I scripts/study-provisional.py --measure \
    target/release/examples/provisional "$FIXTURES" > "$PRIVATE/trials.csv"
python3 -I scripts/study-provisional.py --csv "$PRIVATE/trials.csv"
python3 -I scripts/study-provisional.py
```

The last command reproduces these figures from the
[64 timed observations](data/provisional.csv). Each duration is the
median elapsed time to project **all** provisional events of one run.
Changes are paired medians and observed ranges.

| Cycles | Events | A ms | B ms | Paired change |
|---:|---:|---:|---:|---:|
| 2 | 4 | 0.119 | 0.086 | −26.73% [−41.56, −13.53] |
| 32 | 64 | 8.163 | 0.761 | −90.66% [−90.86, −90.37] |
| 128 | 256 | 116.307 | 3.151 | −97.30% [−97.36, −97.18] |
| 256 | 512 | 450.774 | 6.685 | −98.52% [−98.54, −98.46] |

B was lower in all 32 pairs. Retain it for live projections. At fixed
plan width its work grows linearly with cycle count. The two sets of
module IDs remain bounded by the plan. The regression test covers all
256 success masks for two modules across four cycles under both frozen
models. It compares each successful prefix with a fresh full calculation.

These measurements cover one machine with other development activity,
short warm-cache trials and a synthetic two-module shape. They isolate
projection cost. They cannot establish an effect on measured workload
speed, wall duration, retention or score stability. Scores, category
weights, calibration state and full finalisation are unchanged.

## Interrupted attempts and live messages

A separate, frozen guest corpus contained 290 bundle and log pairs.
Two legacy pairs lacked the underlying workload profile. The other 288
had 50,942 events including 26,576 sample messages and 18,104 telemetry
ticks. Of those ticks 16,862 carried cgroup intervals. Summing their
durations from admission reproduced the prefix bound at every reading.
The private input manifest had SHA-256
`9577a6d25c35cbc34bf3da8bfae1f3c63632a7f5aa82d2fc4bcdb7e2dd337f91`.

Count the samples between each started and terminal module event, then
join attempts in order with the signed module list. There were 453
attempts, comprising 318 completed, 76 degraded, 32 cancelled and 27
failed. Of the 59 interruptions, 34 emitted no sample. The other 25
supplied 425 observations that would be lost by examining only final
metrics. We retain every warm-up and measured observation.

| Interrupted source | With observations | Without observations | Warm-up | Measured |
|---|---:|---:|---:|---:|
| CPU | 21 | 9 | 65 | 300 |
| Memory | 1 | 1 | 6 | 30 |
| Transfer | 3 | 3 | 4 | 20 |
| Storage | 0 | 3 | 0 | 0 |
| Database, cache, deployment and WordPress | 0 | 18 | 0 | 0 |

The [stream contract](../REALTIME-PROTOCOL.md#checking-a-current-attempt)
bounds what could have happened before interruption. Regression fixtures
re-sign impossible orderings, worker counts, calibration timings, I/O
budgets, hidden interpreter results and network transfers. An interrupted
trace may show feasible work without demonstrating a successful result.
The 290 pairs remained verifiable before and after these checks. Empty
interruptions give no empirical sample coverage of their workload's
interrupted path. Use the synthetic tests for those paths.

The subsequent live-message check included 348 pairs, with 346 current
logs, 468 completed or degraded attempts, 468 projections, 188 warnings
and 2,190 heartbeats. The new reader accepted all pairs, including 40
cancelled runs and 24 failed runs. It rejected newly signed mutations
that the earlier reader accepted, including a score appearing before the
module it described and a heartbeat claiming its own sequence number.
A producer omitting the entire provisional series remains distinguishable
from one emitting it. The v1 reader accepts both. A partial series cannot
pass by omitting only a selected projection.
