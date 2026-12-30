# How does storage choose the number of operations?

## A short run that must remain in the record

An [x86-64 archive job](https://github.com/davabe/darcbench/actions/runs/52747622556/job/163260351725)
reported 845 reads and two writes per random QD1 repetition. Version 3.1.3
retained the observations and omitted the write p99. Verification accepted
the partial evidence. Release coverage failed. The log does not contain
the probe clocks. No diagnosis of that runner's disk or scheduler follows
from those counts.

At the Quick target of 200 ms, one probe of a single operation lasting
100 ms would select two. This is a synthetic example. A rare pause and a
persistently slow device need different treatment. The earlier
[95-operation case](2026-12-15-storage-evidence.md#quick-release-coverage)
also illustrates the discontinuity in p99 coverage around 100 operations.

## Storage 4.0.0

Start a fresh baseline. The timed operations, offset streams per phase,
per-shape quotas and rank calculations keep their original definitions.
The amount of work selected can change. Archive tests still require all
33 Quick metrics, including **both** p99s in the original run. A consistent
partial record fails that requirement.

1. After the ramp, use one batch of one request per worker. For random
   QD1 read and write, start at 16 batches. Time three independent probes
   of this size, advancing the attempted-probe number for each stream.
   A failed probe stops the module. Record all durations as positive
   integer nanoseconds in acquisition order. Charge all operations and
   elapsed time, even for an extreme clock.
2. Let `b` be the current number of batches, `D` the worker count, `T`
   the target in nanoseconds and `m` the median of the three clocks.
   Stop if `4m ≥ T`. Otherwise propose `floor(bT / (4m))`, limited to
   the range from `2b` to `16b`. At most `floor(remaining / (3D))`
   batches per probe fit. If fewer than `2b` fit, stop on the current
   median. Otherwise take the smaller of the proposal and the available
   room. Repeat with three equal probes. Never time a tiny remainder.
3. Select `bT / m` batches rounded to nearest, halves upwards, with a
   minimum of one. Multiply by `D` and enforce the per-repetition
   operation limit. The budget flag covers a restricted probe step or
   a repetition at the limit.
4. For random QD1 only, a projection below 100 can still support p99.
   If `100m ≤ 4bT`, schedule exactly 100 **real operations** for every
   warm-up and measured repetition. Otherwise keep the shorter projection.
   Freeze the count before warm-up. No pooling, data imputation or
   repetition after a disappointing result is permitted.
5. Require five measured repetitions in Quick and a positive p99 rank
   time in every repetition. Keep all rank observations even if a p99
   cannot be published.

The four-window bound limits the predicted cost of collecting the minimum
sample. At a 200 ms target it corresponds to 8 ms per QD1 operation. A
projection just over that boundary may round to 25. It retains the short
count and withholds p99. The bound does not constrain an individual
kernel call or guarantee the duration of a later repetition. Predictions
near the boundary may change sides. The floor establishes eligibility
only. At 100 requests just one observation lies above rank 99.

## Independent checks

The [producer](../../crates/darcbench-modules/src/storage_mixed/calibration.rs)
uses integer timing. The [reader](../../crates/darcbench-report/src/evidence/io_validation/storage/calibration.rs)
derives the entire sequence independently, including the next size, the
last permissible step and rounding. It accounts for the ramp and every
probe before accepting the first emitted sample. The
[Python check](../../scripts/check-storage.py) uses fractions, validates
all eight decisions in the diagnostic report and replays the mixed I/O
write counts from the worker streams.

Run these tests with cached dependencies. They use synthetic clocks
and in-memory evidence. The commands do not start a storage workload.

```sh
cargo test --offline --locked -p darcbench-modules --lib storage_mixed::calibration::
cargo test --offline --locked -p darcbench-report --lib -- storage_v4 interrupted_storage calibration_shows quick_storage_replays
```

The synthetic tests place one fast or slow outlier in each of the three
positions, on both QD1 shapes. They exercise projections of two, 25, 95,
99, 100 and 1,000 requests. The sequential write test leaves 69 operations
unused from a quota of 240 when another valid step would need 240 more.
Separate cases exercise a fully spent quota, invalid clocks, a failed
confirmation, impossible groups, missing time charges and interrupted
attempts without a final context.

## Controlled latency

Use a fresh, disconnected Linux x86-64 virtual machine for each run.
Two volatile 3,328 MiB NVMe namespaces use anonymous memory. Verify the
device serials and capacity, create a two-member RAID1 on those empty
devices and wait for a completed sync. The agent must refuse the initial
busy preview. Put a Linux delay target above the mirror, format the
temporary mapping as ext4 and run Quick with only `storage.mixed` as
an ordinary user. The delay mapping is outside the supported identity
contract. It cannot establish a verified physical disk binding.

Alternate the two directions. Apply 3 ms to reads and 12 ms to writes,
then reverse the delays. Retain the first run under each condition.
The delays are target parameters. Scheduler and filesystem overhead
contribute to the observed timings. Verify both the signed bundle and
event stream. Check the operation counts and every diagnostic. Confirm
that the scratch name is absent. Only after unmount and removal of the
mapping, exercise the degraded-array refusal on the disposable mirror.
No physical disk is used as a workload target.

| Injected delay (read / write) | Storage 3.1.3 | Storage 4.0.0 |
| --- | --- | --- |
| 3 ms / 12 ms | Both p99s withheld | Read reached the floor, write withheld |
| 12 ms / 3 ms | Both p99s withheld | Write reached the floor, read withheld |
| 16 ms / 16 ms | No trial | Both p99s withheld |
| 2 ms / 2 ms | No trial | Both reached the floor |

The last case exercised a second complete group in each direction. In
every case a short primary series retained all five measured rank
observations. Independent replay agreed with all eight decisions on
every v4 run and accepted both v3 recordings by their original rules.
All six runs respected their existing logical write allowances. Each
guest refused the busy and degraded previews. These observations
exercise decision paths. They cannot establish a physical performance
gain, infer the cause of the historical CI failure or predict how
often a real device will approach the cutoff.

## Controls without the delay target

In separate boots, mount the temporary ext4 filesystem directly on the
healthy mirror. Use Quick, Standard, Deep and two minutes of Endurance,
each with only the storage module. The equipment is virtual, the profile
is Custom and its underlying schedule is recorded separately. Include
mirrors with and without an internal bitmap. For each completed pass
check all eight decisions, ten metrics, every retained repetition and
the logical write charge. Replay the original signature, event log and
telemetry. For Endurance reserve a full pass before each cycle and refund
only the documented unused bytes from a completed attempt.

All four schedules completed with both p99s present throughout. The
Endurance case also exercised a budget-limited probe search. The agent
finished before the requested duration when another cycle at the observed
mean duration would have exceeded it. That stopping rule is independent
of the logical write allowance.
