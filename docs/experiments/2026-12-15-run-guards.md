# Admission, watchdog observations and cancellation

These tests ask whether an eligible run can become unsafe after admission
and how much concurrent cancellation polling costs. The local candidate
keeps the original stop thresholds. This is a safety and overhead study.
All full workloads ran inside disposable x86-64 QEMU TCG guests with
loopback only, two vCPUs and a nonprivileged agent (UID 1000).
No host service took part.

## Headroom can change between worker allocations

Use Quick with only `memory.bandwidth` and a new cgroup v2 inside the guest.
Start at 1 GiB. Check the plan with `doctor` and start the run. After
the module starts, wait 750 ms and lower the guest limit to 640 MiB only
if current use is below 200 MiB. Retain both cgroup counters and the complete
event stream. Never change a host limit for this test.

| Observation | Original check at module entry | Recheck before each buffer set |
|---|---:|---:|
| Planned peak, bytes | 201,326,592 | 201,326,592 |
| Charged just before change, bytes | 81,014,784 | 76,312,576 |
| Cgroup peak, bytes | 215,883,776 | 148,529,152 |
| Wall, s | 112.095 | 42.863 |
| Returned metrics | 13 | 0 |
| Run / module | Completed / degraded | Cancelled / failed |
| Cgroup max / OOM / OOM kill events | 0 / 0 / 0 | 0 / 0 / 0 |

With 657,158,144 bytes available, the later allocation exceeded the 25%
ceiling. The candidate stopped before preparing those buffers. The earlier
build could breach that policy without hitting the kernel limit. These two
trials test a decision at different observed times. Neither duration
estimates the cost of the live check. A check cannot guarantee future free
space. The module now also compares the worker minimum against the smaller
of the frozen plan and available memory after evidence retention. Replay
checks completed plans against the signed preflight budget.

See `worker_floor_includes_the_reserve_frozen_by_the_real_run_plan`
and `the_next_shape_needs_a_fresh_memory_check_before_first_touch`.
The first test uses a simulated 256-worker inventory on either side of
the exact integer boundary.

## The first sample is already a thermal observation

A separate empty guest had **no hardware monitor**. Install a synthetic
`coretemp` fixture there with one package and a critical point at 88 °C.
Serve 64 °C to the initial doctor, 86 °C on run preflight, 88 °C on the
initial watchdog read and 87 °C thereafter. Use a FIFO for each transition.
Run Quick with only `cpu.mixed`. This exercises the reader, policy, ordering,
persistence and independent replay without physical heating.

| Observation | Earlier build | Candidate |
|---|---|---|
| Preflight | Warn at +2 °C | Warn at +2 °C |
| First saved temperature / margin | 87 °C / +1 °C | 88 °C / 0 °C |
| Modules queued / metrics returned | 1 / 10 | 0 / 0 |
| Events / signed prefix | 86 / 84 | 7 / 5 |
| Wall, s | 14.257 | 1.092 |
| Run / independent verdict | Completed / Custom | Cancelled / Invalid |

The initial CPU interval is unavailable until a second counter reading.
The thermal check now consumes the first value immediately. Both runs
preserve consistent event logs. Verification returns 3 on the invalid
run even with a valid signature. The same distinction applies to the
cancelled memory trial.

For external load, a whole container phase can fit between two samples.
Tests advance a generation on entry and exit and cross a missing CPU
read. An interval spanning either transition cannot contribute to the
load streaks. The raw residual remains visible, including in the
recorded peak. Container work can account for that entire value. The
preflight message distinguishes unknown counter coverage with an active
guard from known incompatible scope with an unavailable guard.
See `a_suspension_between_polls_excludes_even_a_delayed_cpu_interval`.

## Cancellation polling

The earlier synchronous worker loop called
`tokio_util::sync::CancellationToken::is_cancelled` (0.7.19). This
implementation takes a lock on the shared node. The replacement is a
one-way atomic flag. A release store follows recording the stop reason.
An acquire load tests it at the same polling sites. Asynchronous service
shutdown still uses its token. Threaded tests check visibility, the first
reason, cancellation during launch and a signed terminal result.

### Cost of an uncontended or shared read

The [standalone diagnostic](../../scripts/study-cancellation.rs) runs
100,000 checks per worker. Use the locked release dependencies in a clean
target directory with Rust 1.97.1. On a suitable development machine,
select masks from its own topology. The masks below were local to a
dual-socket E5-2699 v3. No worker was pinned individually.

```sh
cargo build --release --locked -p darcbench-agent
deps=target/release/deps
set -- "$deps"/libtokio_util-*.rlib
test "$#" = 1 && test -f "$1" || exit 1
rustc --edition 2021 scripts/study-cancellation.rs -C opt-level=3 \
  -C panic=abort -C lto=thin -C codegen-units=1 -L dependency="$deps" \
  --extern "tokio_util=$1" -o target/poll-probe
timeout 20s nice -n 16 taskset -c 28-31 target/poll-probe > target/same.csv
timeout 20s nice -n 16 taskset -c 12,13,28,29 target/poll-probe > target/both.csv
```

A is the token and B the flag. For each worker count use ABBA BAAB BAAB
ABBA with eight adjacent pairs. Divide the span from the first start to
the last end by all calls. This measures throughput including skew.
Sub-nanosecond values are possible across several threads. The change
is the median of 100 × (B/A − 1) with the observed range.

| Allowed sockets | Workers | A ns/call | B ns/call | Paired change % [min, max] |
|---|---:|---:|---:|---:|
| 2 | 1 | 20.598 | 0.883 | −95.71 [−95.73, −93.56] |
| 2 | 2 | 73.857 | 0.605 | −99.25 [−99.43, −98.48] |
| 2 | 4 | 123.400 | 0.469 | −99.57 [−99.80, −99.09] |
| 1 | 1 | 20.729 | 0.884 | −95.73 [−96.29, −95.14] |
| 1 | 2 | 78.233 | 0.631 | −99.18 [−99.46, −98.79] |
| 1 | 4 | 92.462 | 0.288 | −99.67 [−99.72, −99.48] |

The first three rows used a mask spanning two sockets. Scheduling
within a mask is uncontrolled. No package throttling was observed.
All four multi-worker settings met the exploratory 20% cost reduction
criterion.

### Cost over a complete run

A second experiment used 6 GiB guest memory, emulator affinity 30–33 and
one boot. Builds and other guests ran in parallel. Use fresh agent state
and doctor before each invocation. Allow 800 s per invocation. Quick
with `--modules cpu.mixed,memory.bandwidth` preceded Quick with
`--modules web.static`. Versions stayed at 1.2.0, 3.1.1 and 2.0.0
respectively in both arms. Repeat the same 16-run order per task. Preserve
each signed bundle, event log and child resource record. Verify all three
of signature, score and replay before the
[paired analysis](../../scripts/study-cancellation-pairs.py).

| Task | A / B wall s | Paired wall change % [min, max] | A / B CPU s | A / B peak RSS KiB |
|---|---:|---:|---:|---:|
| CPU and memory | 64.623 / 63.195 | −4.52 [−29.41, +47.57] | 82.834 / 79.928 | 206,864 / 206,812 |
| Web | 12.304 / 12.286 | −0.26 [−1.37, +2.40] | 20.806 / 20.772 | 14,828 / 14,700 |

Wall includes decoding the result. CPU covers user and system time of
the run. Per-run peak RSS includes doctor. All 32 runs completed.
Quick used five measured repetitions. Median relative MAD within runs
went from 1.279% to 1.110% for CPU, 0.878% to 1.107% for memory and
1.780% to 1.826% for Web. One CPU module in each arm and four memory
modules in A and one in B recorded high variance. The paired change for
single-worker random reads ranged from −87.94% to +708.13%. The fast
and slow groups need separate investigation even when repetitions agree.

Small keep-alive capacity changed by a median +12.64% [+5.26, +26.06].
Latency offers were 473.95–550.71 and 531.56–597.45 requests/s at the
same 25% share. All 80 measured windows had only one position above
the p99 rank. No fixed-rate latency comparison follows from these runs.
Neither median wall change crossed the planned +15% investigation point.
The decision to keep the atomic read rests on visibility tests and
reduced polling cost. This study cannot establish a throughput gain
on a real server.

## Evidence identifiers

SHA-256 of private plans and release executables. The unmodified bundles,
events, raw timings and checks remain outside the repository.

| Item | SHA-256 |
|---|---|
| Earlier memory and thermal agent | `e86549c029eeeeb379a585f5347b4cbb2032f6337c67c8aaa378fb336c16eba5` |
| Memory recheck | `abd293d9fc38c8c6e89ea7d79e187969fb5e0b38f08e776976b5454cc02a51e3` |
| Thermal recheck | `3b38f04217a9410c7d3d361f840ef2e4accd2503407999272cf5fc6dac0c3c55` |
| Read cost plan | `450ede18b39c40a5cb9997ffc29907a6eba5ad29cd5d98ac4b53fb2fd04ff398` |
| Paired run plan | `86b7946d2c5773ed24b934cfb5efe9ce4fe84fade9fa63380519c3de2bfedbc2` |
| A | `68b40a6b03c0f416ae3efdd502c9f8eda299ea93207ba2f935f1df079b8edd87` |
| B | `f6526b7431ab39ec45cf93503b10fbf852987d9ed0e22a680b718b6669f8c360` |
