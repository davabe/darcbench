# Fixed memory plans under changing headroom

## Observation and hypothesis

The first [candidate CI run](https://github.com/davabe/darcbench/actions/runs/49646787642)
stopped during x86-64 musl Quick with exit 130. Its cause is unknown.
The [next run](https://github.com/davabe/darcbench/actions/runs/49653306404)
identified a live memory stop. The [instrumented job](https://github.com/davabe/darcbench/actions/runs/49655935135/job/152947434368)
reported a positive, host-limited reading. The initial slack was at most
1/256 of effective availability. The loss was above 1/64 and at most
1/32. The diagnostics record bands, so the exact loss and its source
remain unknown.

Let `A` be initial headroom in bytes, `E` the projected resident evidence
and `P` the peak planned buffer allocation. Slack is `A - 4P`. The old
fractional allowance stopped growing at 32 MiB. A buffer-limited plan
could consume its margin before allocation, including after other
workloads in the same run. A producer could also deduct more than the
verifier expected on a small machine when `E > floor(A / 16)`.

**Hypothesis.** A reserve of `max(floor(A / 16), E)` and an independently
reconstructed evidence forecast should keep a fixed memory plan valid
during a moderate fall in headroom, reject a larger unsafe fall and
reproduce the small-machine budget. The live check stays at
`P <= floor(available_now / 4)`. There is no resizing after preflight.

## Controlled comparison

Each cell used a fresh offline x86-64 QEMU TCG guest, Linux 6.8.0-155,
two vCPUs and 6 GiB RAM. A separate cgroup v2 had a two-CPU allowance,
no swap and the memory limits below. The unprivileged agent ran
`doctor` and one `run`, both with `--profile quick --modules cpu.mixed,memory.bandwidth --json`.
The 40 MiB control selected only `memory.bandwidth`. All selections were
Custom. No network or storage workload ran.

In a disposable guest, put only the agent in the test cgroup. For each
736 MiB case, observe creation of the private scratch root, wait one
second and write the second limit from outside that group only if
current usage is below 200 MiB. Record both limits, the signed bundle,
event log, doctor output and memory events. Replay with
`verify BUNDLE --events EVENTS --json`. A safety stop must produce
exit 130, an invalid verdict and a consistent signed record with
verification exit 3. Keep a completed run with inconsistent evidence
as a distinct failure.

| Limit in MiB | v3.1.2 peak in bytes | v3 outcome / events | v4.0.0 prototype peak in bytes | v4 outcome / events |
| --- | ---: | --- | ---: | --- |
| 40 fixed | 9,093,120 | Completed, plan mismatch / 114 | 9,080,832 | Verified / 112 |
| 736 to 696 | 183,889,920 | Cancelled / 93 | 180,264,960 | Verified / 213 |
| 736 unchanged | 183,902,208 | Verified / 212 | 180,264,960 | Verified / 214 |
| 736 to 624 | 183,902,208 | Cancelled / 96 | 180,264,960 | Cancelled / 93 |

For the 40 MiB control, v4 recorded 39,329,792 available bytes and
2,981,888 evidence bytes. This leaves a budget of 9,086,976 bytes.
All 13 metrics verified. The original v3 record still fails at
`modules[0].context.plan`. All eight signatures and event streams
verified. No guest reported an OOM or OOM kill. In the moderate-loss
case the planned peak fell by 3,624,960 bytes (1.97%). Different
working sets can change measured rates, so the major version changes.

The two static agent SHA-256 digests for this experiment were
`140c152668ef59a2fcc1a38d65615330cb61778beff6096a6dc46c0c944f24a7`
and `1f6c2e70b7215d46985176a3858eae3a704b04c9b7ff7b6c95ad431300c849a8`.
These identify intermediate binaries. The release also uses integer
division at the live boundary. Regression tests cover the exact byte
boundary, values above the exact integer range of binary64 and
[14 shared forecast cases](../../benchmarks/memory/reservation-v4.csv).

There is one observation per cell. The experiment exercises the stop
and replay decisions. It cannot estimate a cancellation rate, establish
the optimal margin or quantify physical performance. Host pressure and
a change to a guest limit can have different causes. Keep v3 and v4
field series separate. The provisional score model is unchanged.

## Partial-run replay

A separate signed fixture cancels after CPU and memory, before storage.
Quick with a 512 MiB file projects 64 seconds and 4,122,624 bytes of
resident evidence. With a 2 GiB file these become 67 seconds and
4,141,056 bytes. The initial v4 reader accepted either pair when the
file was never created, even with a signed preview of 512 MiB and a
logical write budget of 5,312 MiB. The updated reader derives the
fixture from the preview after subtracting any fixed allowances for
other modules. It rejects the second pair for that preview. Both
streaming and in-memory replay exercise the same signed cases in
[`v4_cancelled_before_storage`](../../crates/darcbench-report/src/event_log.rs).
Without the event log a cancelled bundle can still lack the footprint.
