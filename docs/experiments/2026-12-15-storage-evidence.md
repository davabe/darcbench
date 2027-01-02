# Storage evidence for storage.mixed 3.0.0 through 3.1.3

This page describes the v3 sizing policy. For new runs see the
[storage 4.0.0 calibration and replay](2026-12-30-storage-calibration.md).

2026-12-15 · Source audit, synthetic timing and bounded file tests

**A pass has a hard limit on logical write payload. The QD labels identify synchronous workers. The reported p99 is the median of per-repetition percentiles.** The [implementation](../../crates/darcbench-modules/src/storage_mixed.rs) and [published manifest](../../benchmarks/storage/storage.mixed.json) keep all ten metric keys, units, directions and scoring weights. Version 3 changes calibration, offset selection and work limits. Compare like versions, matching plans, filesystems and I/O modes. The scoring formulas are unchanged.

The initial study established invariants with bounded file tests. Two
subsequent guest studies checked [percentile selection](#fio-rank-replay)
and [scratch identity](#scratch-identity). Throughput agreement on
physical storage and power-loss durability remain untested.

## What the clocks measure

The reference is the [fio manual, revision 3.43](https://fio.readthedocs.io/en/latest/fio_doc.html), consulted on 2026-12-15. The closest reference engine for positional reads and writes is `psync`. The following mappings describe experimental controls for a future comparison.

| DARCBench observation | Closest fio control or output | Interpretation |
|---|---|---|
| Sequential QD1 | One synchronous job, 1 MiB blocks | Consecutive blocks from a seeded start, wrapping at the end of the fixture. |
| Random QD1 | One job, 4 KiB blocks, `norandommap` | Offsets are drawn with replacement. A block can recur within a repetition. |
| Random QD16 | 16 synchronous jobs at depth 1 per job | A launch barrier precedes each batch. Worker i owns blocks congruent to i modulo 16. Each worker can issue one operation at a time. The OS controls actual overlap and device depth. |
| Mixed QD16 | Random mixed access, `rwmixread=70` | Each draw targets 70% reads. Use the observed counts to inspect short samples. |
| QD1 read or write p99 | Synchronous completion latency, `clat` | Time surrounds the positional I/O call. Buffer preparation, offset generation, stamping and percentile selection are outside this timer. |
| `latency_fsync.mean` | Write followed by `fdatasync` per block | Each repetition divides elapsed milliseconds by the number of random 4 KiB write and data-sync pairs. Its headline is the median of those means. |

The [fio depth and latency definitions](https://fio.readthedocs.io/en/latest/fio_doc.html) distinguish concurrent jobs, requests in flight per job, completion latency and total latency. DARCBench measures elapsed wall time across worker creation, synchronization, buffer setup, the operation loop and joining workers for throughput and write-plus-sync cost. Per-operation QD1 clocks exclude that setup. A comparison needs aligned timing windows and the same offset policy. Matching a nominal depth alone does not establish matching concurrency.

The [Linux data synchronization contract](https://man7.org/linux/man-pages/man2/fsync.2.html) allows `fdatasync` to omit metadata irrelevant to subsequent data retrieval. The metric includes the write and repetition overhead. It cannot isolate the barrier cost or prove persistence after a power cut. Ordinary random-write p99 has **no per-write sync**. The [fio sync options](https://fio.readthedocs.io/en/latest/fio_doc.html) also warn that periodic synchronization can be skipped for unbuffered I/O. A future hardware comparison should verify the actual data-sync calls.

## Tail evidence

For a measured repetition with N operations, the module sorts the observed QD1 latencies and takes one-based rank `ceil(99 × N / 100)`. N must be at least 100 in every measured repetition. At N = 100 the selected latency is the second largest. A single exceptionally slow operation can therefore leave the p99 unchanged. N = 100 is a reporting floor, with no guarantee of precision.

A synthetic example illustrates sensitivity to the aggregation rule. Give each of five repetitions 100 observations. In each of the first two repetitions, 96 calls take 1 ms and four take 100 ms. In each remaining repetition all calls take 1 ms.

| Statistic | Result |
|---|---|
| Per-repetition p99 | 100, 100, 1, 1, 1 ms |
| Published median of five p99 observations | 1 ms |
| Pooled rank 495 among 500 calls, with 492 fast calls | 100 ms |

Warm-ups stay in the primary metric samples. Tail metrics retain one observation with the source duration for each measured repetition. Under the primary key in `context.io_counts`, the bundle records N, the selected rank, the p99, the counts strictly below and equal to it, and the sum of operation latencies. The [independent evidence checks](2026-12-15-io-validation.md#what-the-tail-evidence-can-prove) use those counts to bound the sum. The raw operation stream is discarded. A reviewer can recompute summary statistics across repetitions, but cannot reconstruct individual request times from the bundle. A future fio comparison should calculate the same order statistic per window before taking the median.

A primary metric raises a variability warning when **both** CV and scaled relative MAD exceed 0.20. Tail CV above 0.60 is informational. A measured repetition below 20 ms remains visible and raises a validation warning. The direction-adjusted retention ratio uses the median of the first and last `floor(n / 3)` measurements. With seven measurements both groups contain two values and use the midpoint of each pair. Throughput uses end divided by start. The write-plus-sync cost uses the inverse. A ratio below 0.70 flags short-run deterioration. This procedure does not establish steady state or diagnose its cause.

## Logical write limits

Let S be the integer number of bytes in 600 MiB/s times the profile target duration. The previous preflight allocation per pass is preserved. Each write shape gets one allowance for the ramp, one shared by **all** calibration probes and one per warm-up and measured repetition. The allowances in units of S are 2 for sequential write, 0.25 for random QD1 write, 1.5 for random QD16 write, 1 for mixed QD16 and 0.25 for write plus data sync. They sum to 5. For safety, every mixed operation counts as a potential write when sizing the workload.

The maximum logical payload per pass is the fixture size plus `5 × S × (2 + warmups + measured)`. The table assumes the largest permitted fixture of 2,048 MiB.

| Profile | Target | Warm-ups | Measured | S | Maximum per pass |
|---|---:|---:|---:|---:|---:|
| Quick or Endurance | 200 ms | 1 | 5 | 120 MiB | 6,848 MiB |
| Standard | 300 ms | 2 | 7 | 180 MiB | 11,948 MiB |
| Deep | 500 ms | 3 | 11 | 300 MiB | 26,048 MiB |

Quotas round down to whole batches of one or sixteen operations. A ramp runs up to 64 operations. Sequential operations cap at 2,048 per phase and 4 KiB operations cap at 131,072 per phase. Calibration scales from the actual probe count and cannot spend a repetition's quota. A fast device can hit the limit before the target duration. Endurance repeats the pass, so its total depends on the actual cycle count. Filesystem metadata, journaling, compression and device-level write amplification can change physical wear.

For each completed pass check the following relationships.

- `logical_write_bytes` equals the fixture size plus the workload-level logical byte counts. It must be at most `logical_write_limit_bytes`.
- For each primary key, `operations_all_phases` equals `ramp_operations + probe_operations + operations_per_repetition × (warmup_reps + measured_reps)`.
- Multiply `writes_all_phases` by the block size to obtain the shape's logical write bytes. Each `measured_write_counts` entry is the observed write count for one measured repetition.
- `budget_limited` means the probe allowance was exhausted or the selected operation count hit its limit. The signed `calibration` operation count includes all workers.

## Endurance write reservations

The current Endurance set can contain CPU, memory and storage. Only storage spends logical write volume. The [preflight](../../crates/darcbench-agent/src/preflight.rs) records the fixture size once in `estimated_bytes_written`. A full pass reserves that size plus 4,800 MiB. The initial budget in `estimated_write_volume_bytes` equals this reservation times the projected cycle count.

To reproduce the projection, include only the selected workloads. CPU 1.1.1 budgets 16 s for ten shapes. Memory 3.0.0 budgets 34 s for thirteen shapes including allocation. Storage 3.0.0 budgets 13 s for eight shapes plus `ceil(fixture MiB / 600)` seconds for filling the file. Each shape budgets eight 200 ms phases. The projection uses `max(2, floor(target seconds / estimated pass seconds))`. A custom duration or selection still uses the Endurance workload.

The [runner](../../crates/darcbench-agent/src/runner.rs) reserves the whole pass **before** opening each cycle window, including one interrupted before storage starts. A completed or degraded storage pass returns the unused portion if its limit agrees with the reservation and its positive byte count fits. Failed, cancelled or absent passes and inconsistent counters earn no refund. The runner stops before a cycle it cannot fund and retains earlier results. The projected cycle count can therefore differ from the actual count. The [signed event replay](2026-12-15-io-validation.md#endurance-replay) checks the initial budget and each reservation. A full charge on failure is a conservative accounting rule. The actual failed-attempt write volume is unknown.

## Fixture integrity and cancellation

Preflight checks the agent state reserve and scratch capacity separately, since their filesystems can differ. The planner takes one eighth of available scratch space, clamps it to 64–2,048 MiB and rounds down to whole MiB. Admission also requires the fixture to leave 2,048 MiB free. For a selected size `k` below 2,048 MiB, free space `F` in MiB must satisfy both `F ≥ 2,048 + k` and `F < 8 × (k + 1)`. The smallest admissible size is **292 MiB**, reached at 2,340 MiB free. With 2,339 MiB free the planner still selects 292 MiB and admission fails. Unknown space produces a nominal minimum plan that cannot pass admission. The signed fixture size can establish feasibility. It cannot recover the host's exact free-space reading.

The agent supplies a private directory. The module rejects symlinks in its walk and an existing fixture name. It exclusively creates a mode-0600 file, removes the empty directory entry immediately and checks that the descriptor names an unlinked regular file. On Linux, [unlinking an open file](https://man7.org/linux/man-pages/man2/unlink.2.html) keeps it usable until its last descriptor closes. A crash between creation and unlink can leave an empty name. The module never deletes a previous occupant.

The module checks the one-eighth free-space share and a 2 GiB reserve again on the open filesystem before filling. Concurrent consumers can still exhaust space later. It syncs deterministic high-entropy data, verifies length and reads back the first and last 4 KiB. This is an edge check, with no full-file checksum or read-after-write verification of the measured requests. Each phase, probe, repetition and worker has its own deterministic stream. Offsets and data may repeat across separate passes. Each write stamps every 4 KiB region before the per-operation timer.

For `tmpfs`, `ramfs` and `hugetlbfs`, free filesystem space alone cannot establish memory headroom. Preflight includes the fixture plus 4 MiB of buffers in the storage peak memory estimate for these filesystems and when it cannot identify the backing store. Before filling a memory-backed fixture the module checks the open descriptor's filesystem type and reads current host and cgroup headroom. It refuses an unavailable memory budget or a peak above 60% of available memory. A successful memory-backed pass still requires a validation warning.

The agent requests [direct I/O on the existing descriptor](https://man7.org/linux/man-pages/man2/F_SETFL.2const.html) and requires a complete aligned read. A rejected flag or unsupported transfer permits a disclosed buffered fallback. Other read failures abort. [Linux direct I/O semantics](https://man7.org/linux/man-pages/man2/open.2.html) depend on the filesystem and alignment. A successful probe cannot establish the absence of controller or server caches. Buffered, memory-backed and unidentified filesystems trigger a validation warning.

Cancellation is cooperative between fill chunks of at most 1 MiB and between operations. A pending kernel I/O or synchronization call can delay termination. A worker error stops further work once peer workers observe it. The module withholds results after an I/O failure.

## Reproduction

Run from the repository root with cached Rust dependencies. The commands exclude the full workload. File tests create private temporary directories and use files of at most 2 MiB. The calibration tests simulate a device reporting zero elapsed time to exercise the worst-case operation limits. The report tests use synthetic records in memory.

```sh
cargo test --offline --locked -p darcbench-modules --lib storage_mixed::tests:: -- --skip a_full_run
cargo test --offline --locked -j 2 -p darcbench-report --lib -- evidence::io_tests::storage event_log::tests::endurance
```

The tests cover quota arithmetic, exact batch sizing, disjoint worker stripes, distinct seeds, interrupted fill and write loops, failed probes, truncated or corrupt edge data, foreign links, cleanup and parity with the published manifest.

## fio rank replay

**Question.** Can a reviewer reproduce the requested nearest ranks
directly from fio's JSON percentile values? Compare two reductions of
each individual fio completion log. This removes device drift between
the reductions. It leaves engine speed and offset sequences untested.

Use a private, disconnected x86-64 QEMU TCG guest, two virtual CPUs,
6 GiB RAM, Linux 6.8.0-155-generic. Mount a new 3 GiB ext4 image on
guest tmpfs via a guest loop device and verify the backing file. Keep
the state in its own subdirectory. The first launch at the filesystem
root was refused by the agent. Only the subsequent launch reached the
workload. Run both programs as UID 1000 with no capabilities.

The Quick `storage.mixed@3.1.0` control used direct I/O, a 383,778,816
byte fixture and five measured windows. It signed ten metrics in
24.637 s and verified successfully. Logical writes were 507,891,712
of the permitted 5,416,943,616 bytes. The final QD1 random write
rate was 63% of the opening rate and the module was degraded. This
RAM-backed setup cannot establish a hardware cause. Static binary
SHA-256 was `b98f3b935cdf3af9cbde0e510589d746ec8958a26737ad4653b1d39c3778da39`.

Create a **separate**, exclusive regular file in a new private guest
directory. Fill it with random bytes to the same size and sync it.
Run fio 3.36 with `allow_file_create=0`, `psync`, `direct=1`, one thread,
one job, depth 1, 4,096 byte blocks, random access with replacement,
`randrepeat=1` and seed 42. Match `number_ios` to the observed QD1
counts, 282 for reads and 450 for writes. Alternate RW, WR, RW, WR,
RW with a separate job per letter. Then run WR for each of 999,
1,000, 1,001 and 2,000 operations. Keep the JSON for 50, 95, 99 and
99.9 percent and the corresponding per-operation completion log from
`write_lat_log` with `log_avg_msec=0`. Remove the temporary file on
exit. A preliminary pair at 1,000 operations also showed the boundary
effect. It is separate from the 18 jobs below.

The [audit](../../scripts/study-fio-quantiles.py) checks the count,
direction, block size, byte count, extremes and mean. It computes
`ceil(p × N / 1000)` exactly for integer permille p. It compares the
midpoint of the histogram bin containing that observation with fio's
reported value. Run it on the retained files with matching stems.

```sh
python3 -I scripts/study-fio-quantiles.py "$PRIVATE"/jobs/*.json > "$PRIVATE"/ranks.csv
```

| Relation to the reported bin | Rows |
|---|---:|
| Selected rank only | 40 |
| Selected rank and next observation share a bin | 28 |
| Next observation only | 4 |
| Neither | 0 |

Of 72 checks, 60 have at least one position above the requested rank.
The other 12 include p99.9 below the reporting floor. All four
disagreements were at p99.9, in both directions at N = 1,000 and
2,000. For example at N = 1,000 the read at rank 999 took 2,479,110 ns.
Its bin midpoint is 2,473,984 ns. The reported 3,620,864 ns is the
bin for the last read. The [fio 3.36 implementation](https://github.com/axboe/fio/blob/fio-3.36/stat.c#L147-L177)
compares cumulative counts to a floating-point threshold. A stored
binary64 approximation of 99.9 lies slightly above the decimal value.
Widening it before division can put the threshold just above 999.
This is consistent with the observed bins. For cross-tool work use
the same integer rule on individual observations. Matching histogram
bins alone cannot prove the same observation was selected.

Version 3.1.1 adds unscored p50, p95 and p99.9 observations to each
measured QD1 read and write repetition. Require at least 2, 20 and
1,000 observations respectively. Withhold the full p99 metric if the
repetition count is below 100 or a selected latency is nonpositive.
Retain the trace and the warning. A short window can therefore yield
fewer than ten published storage metrics.

## Scratch identity

**Question.** If two disks and their filesystem type stay in the same
inventory, can moving the working directory between them escape the
comparison checks? Repeat the guest configuration above using two
new private 3 GiB ext4 images on the host's temporary memory filesystem.
Attach only those regular files as separate virtio block devices.
Pin the guest to host CPUs 32 and 33. No physical device is passed
through. Bootstrap the agent once with the CPU-only Quick subset.
Keep its identity and state for the next four Quick invocations.

1. Mount the first filesystem at the empty scratch directory with
   `relatime`. Run preflight and Quick.
2. Unmount it. Use the second filesystem with the same policy.
3. Switch back to the first with `noatime`.
4. Restore the first with `relatime`.

Unmount between invocations, check the guest mount table and verify
each signed bundle with its own event log. Compare all six pairs
within each guest. Five change the observed device or policy. Pair
1–4 repeats the original mount. Both images remain attached throughout.
The inventory digest stayed fixed within each guest.

| Producer and reader | Different mount or device, five pairs | Restored mount, one pair |
|---|---|---|
| 3.1.1, original reader | 3 called comparable, 2 blocked by variance | Blocked by CPU and memory variance |
| Same 3.1.1 bytes, updated reader | 3 unknown, 2 blocked by variance | Still blocked |
| 3.1.2, first trial | 5 blocked with a storage reason | Blocked by CPU variance |
| 3.1.2, repeat trial | 5 blocked with a storage reason | Comparable |

The original fingerprint was identical in all four invocations. Both
new trials produced three distinct fingerprints, restoring the first
on the fourth run. The repeat retained a memory variance warning on
the policy change. The 12 complete runs lasted 80.519–98.337 s each,
with 33 metrics, direct I/O and 579,325,952–827,400,192 logical bytes
written per run under the same limit and fixture size as above.
Guest steal read zero. CPU temperature was unavailable.

To reproduce, use the following committed trees in row order. The
second row reuses the first row's inputs with the third row's verifier.

| Producer | Git tree |
|---|---|
| Original | `ba7b9c93c1ccc2d87b264eb930500415f970c8ff` |
| First trial | `00c7f8eecc18616ab02adb8469991ccdb5dbe78c` |
| Repeat | `360307c9e7be2ec828989315caac86724c720669` |

The binding uses the open fixture's mount and a unique disk in
the initial inventory, including capacity and partition extent.
A name can be reused. Matching these fields does not establish
persistent physical identity, RAID layout or cache behavior below
the guest. Earlier bundles remain verifiable. Missing device evidence
cannot establish equivalence.

## Quick release coverage

In [GNU Linux CI](https://github.com/davabe/darcbench/actions/runs/49655935135/job/152941542279),
one QD1 random read series used **95** operations per repetition. The
agent recorded nine storage metrics and 32 overall. The verifier reported
one undersampled series. The p99 rank would have been the maximum in
each repetition. A count of 95 alone cannot identify the cause.

At a 200 ms target, synthetic probe times of 2, 32 and 67.5 ms for
1, 16 and 32 operations reproduce the count. A final time of 64.65 ms
selects 99. A final time of 64 ms selects 100. The first two cases
must retain all five rank observations and withhold the metric. These
inputs exercise the arithmetic and do not reconstruct the CI timers.

At [the v3 revision](https://github.com/davabe/darcbench/commit/9f349c6ab101c8e36111c84af52491cc95b3479e)
run `cargo test --locked -p darcbench-modules --lib quick_qd1_keeps`.
The current [reader](../../crates/darcbench-report/src/evidence.rs)
still checks that record with
`cargo test --locked -p darcbench-report --lib quick_storage_replays`.
The reader must reject altered ranks and missing warnings for either
direction. [End-to-end tests](../../scripts/e2e.sh) distinguish a consistent
partial record from release coverage. The release gate still requires
both p99 series, all 33 metrics and zero unresolved or undersampled
tails on each target. The original sample counts, workload version and
write budget are unchanged. No run is repeated to replace a low count.

## Missing p99 in Endurance

A Quick run under AArch64 TCG exposed a coverage problem. The static
executable with SHA-256
`7c996a1663b5668cb081a052a15373e65f1de9a2175457e0c7ac223787002574`
produced nine storage metrics and 32 in total. Verification recognized
all three contracts and no zero rank time. In the
[test](../../scripts/e2e.sh) from commit
`c37eb3e7e504baa9f5a089048f55ad8a7566699b`, the QD1 assertion
combined the sample floor and the worker count. The contract already
enforced one worker. This identifies an undersampled series. The
failure log cannot establish which direction, the operation count
or its cause. Three of 90 checks failed. Retain the strict requirement
for both p99 series in release tests and print the shape and counts
on failure.

In a separate six-cycle fixture, change one QD1 shape from 100 to 99
operations per repetition. Test reads and writes independently, once
in the third cycle alone and once in every cycle. The two regression
tests first reproduced a positive coverage decision and a surviving
aggregate despite the withdrawn rank. The verifier now counts one
distinct undersampled series, including when all six cycles omit it.
The report withholds its comparison, aggregate retention and sensitivity
and shows nine of ten comparable storage metrics. Unaffected series
remain usable. The signed scoring model, producer floor and individual
ranks stay unchanged. See the
[regressions](../../crates/darcbench-report/src/evidence.rs) named
`undersampled_storage_tail_*`.

## Sensitivity of the Quick write warning

**Hypothesis.** With five measured repetitions the workload's single-value
endpoints can point in a different direction from the report's two-value
windows. A reader needs to see which one raised the warning.

Use all completed or degraded `storage.mixed` attempts that record
`short_run_retention_ratio`. This review used 21 distinct original signed
runs from offline x86-64 emulation with temporary files. Twenty had 26
five-repetition attempts in total, including custom cycling runs. One
additional run supplied five series of seven measurements each.

For each recorded write key, remove only warm-ups and keep the original
order and outliers. Recompute the medians at both ends with widths
`floor(n / 3)` and `max(2, floor(n / 3))`. Divide closing by opening for
rates. Divide opening by closing for `latency_fsync.mean`. Count a reversal
only when the two ratios fall strictly on opposite sides of 1. Count a
threshold change when exactly one ratio falls below 0.70.

| Version | Five-value series | Reversals | Changes at 70% | Median absolute difference (pp) | Range (pp) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 3.1.0 | 40 | 3 | 4 | 2.42 | 0.03–34.39 |
| 3.1.1 | 50 | 7 | 0 | 2.26 | 0.35–22.04 |
| 3.1.2 | 40 | 11 | 0 | 5.88 | 0.02–27.28 |
| Pooled | 130 | 21 | 4 | 3.14 | 0.02–34.39 |

Three 3.1.0 series fell below 70% only in the workload check. One fell
below it only in the wider diagnostic. For one 3.1.2 sequential write
series the figures were 107.35% and 80.07% respectively. A deterministic
test with rates 100, 80, 90, 125, 64 gives 64% versus 105%. A separate
sync-cost test gives exactly 70% versus 50%. The strict inequality matters.

The earlier x86-64 musl binary, SHA-256
`3b44f24306b34e980c5d5bb0b77a2908aa00e6a942ee6a05dfeead82c3239d82`,
had no side-by-side comparison. The revised binary, SHA-256
`38392842d77af6c076ad677f29ddf94d787c5c546e58a7a7bf2c8d6fba64118e`,
was tested by reading the same files in a disposable history, running
`report RUN_ID --diagnostics` and `report RUN_ID --html` and parsing both
outputs independently. All 130 pairs and flags agreed with the original
samples to relative tolerance 1e-12 for JSON and 0.00501 percentage points
for rendered values. The five longer series used equal widths and produced
no duplicate rows. All 21 source files retained their original bytes.

These series share machines, runs, cycles and storage paths. The versions
were tested on different fixture sets. Neither the rates of disagreement
nor the speed measurements estimate a population effect. Keep both
windows visible. The warning, workload version, scores and eligibility
rules are unchanged. The data cannot identify which window better predicts
long-run performance on physical storage.

## Linux MD mirror binding in 3.1.3

**Hypothesis.** The original single-device check leaves a supported
reference mirror unresolved. An observed member mapping can identify
the logical target when both members are healthy at the two observations.

Use a fresh x86-64 QEMU TCG guest per case with two virtual CPUs, Linux
6.8, cgroup v2, loopback only and two blank 3 GiB virtual disks backed by
private temporary regular files on tmpfs. Require matching test serials
and sizes. Create a new guest-only MD RAID1 with metadata 1.2, wait for
initial synchronisation and mount ext4 with relatime. For the degraded
control create a different disposable array missing a slot. No host
device is attached. The setup pilot stopped before measurement because
its state directory was unrecognised. Let the agent initialise fresh state
on the mounted volume in each subsequent test.

Run `doctor` then `run` as an unprivileged guest user with
`--profile quick --modules storage.mixed` and verify the saved bundle
with its event log. All four measured runs used direct I/O and a
383,778,816-byte file. All produced ten metrics and verified successfully.

| Workload | Backing | Events | Unresolved targets | Signed logical capacity (bytes) |
| --- | --- | ---: | ---: | ---: |
| 3.1.2 | Two whole disks | 82 | 1 | — |
| 3.1.3 | Two whole disks | 83 | 0 | 3,218,079,744 |
| 3.1.3 | Two GPT partitions, internal bitmap | 80 | 0 | 3,215,982,592 |
| 3.1.3 | Missing member | 82 | 1 | — |

The healthy whole-disk pair had a data offset of 3,145,728 bytes per
member. The partition pair also recorded its parent disk extents and
a 67,108,864-byte bitmap chunk. The comparison uses one logical capacity.
The manifest change leaves the actual workload and scoring unchanged.

The Linux 6.1 implementation reports [component size](https://github.com/torvalds/linux/blob/v6.1/drivers/md/md.c#L4377-L4414)
and [member size](https://github.com/torvalds/linux/blob/v6.1/drivers/md/md.c#L3121-L3125)
in KiB. Member offsets and block device geometry use 512-byte sectors.
Test conversions, overflow, missing slots, recovery, write-mostly members,
ambiguous links and changed policy with synthetic sysfs fixtures. The
verifier cross-checks capacity, parent disks, geometry, shape and version
even when comparison fingerprints are regenerated.

These tests establish observable topology in the guest only. The
[MD status attributes](https://docs.kernel.org/admin-guide/md.html) cannot
prove that both copies contain the same data, that real media are
independent or that state remained constant between observations.
An unresolved binding withholds comparison. It does not prevent the agent
from performing a workload or establish that a degraded system is safe
for benchmarking. Check host health before placing load.
