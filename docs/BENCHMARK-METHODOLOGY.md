# DARCBench benchmark methodology

This document describes the **local Linux agent 0.3.0-rc.3**. Read it
alongside the [module catalogue and version rules](BENCHMARK-MODULE-SPEC.md)
and the [scoring system](SCORING-SYSTEM.md). Historical observations below
retain the workload definitions used to collect them. This release candidate
uses provisional reference values.

## 1. Principles

1. Start with the physical measurements. Compare like workloads, units,
   thread counts, timings and environments before interpreting a score.
2. Preserve the order of measured attempts. A median can hide a large
   slowdown, a single stall or two alternating levels. Show failed attempts,
   outliers, missing evidence and degraded results separately.
3. Account for the observer. The sampler aims for one tick per second and
   skips missed ticks. Its [cost test](../crates/darcbench-inventory/src/telemetry.rs)
   checks a 25 ms average budget. Scheduling, live reporting, the local load
   generator and other work can still affect a measurement.
4. Distinguish observations from explanations. Clock changes, rising steal
   time and temperature can coexist. The suite cannot identify a specific
   provider policy or hardware cause from those observations alone.
5. Keep evidence and validation separate. A signed result can be incomplete.
   Some metrics retain only a summary. Even a reproducible calculation can
   describe a constrained sandbox or a saturated client.

## 2. Timing and repetitions

### Workload plans

The [registry](../crates/darcbench-modules/src/registry.rs) supplies the
default selection in execution order. The counts apply **per profiled metric
per pass**. Targets guide sizing and give no guarantee of elapsed time.
The four fixed container workloads use their own schedules.

| Plan | Work in execution order | Warm-ups | Base measured | Target |
|---|---|---:|---:|---:|
| `quick` | CPU, memory, storage | 1 | 5 | 200 ms |
| `standard` | Quick modules, external network, static web | 2 | 7 | 300 ms |
| `standard-local` | CPU, memory, storage, static web on loopback | 2 | 7 | 300 ms |
| `deep` | Standard modules, PHP, Node.js, PostgreSQL, Valkey, WordPress, container deployment | 3 | 11 | 500 ms |
| `web_only` | Static web, PHP, Node.js | 2 | 7 | 300 ms |
| `read_only` | CPU, memory | 1 | 5 | 200 ms |
| `endurance` | Repeated cycles of CPU, memory, storage | 1 | 5 | 200 ms |
| `custom` | Explicit list required | 1 | 5 | 200 ms |

An explicit list uses the requested workload profile's schedule. For example,
a subset of Deep still uses its longer schedule. The agent records the
workload profile separately from the published `Custom` profile. The fixed
`standard-local` preset expands to a Standard subset with no external
transfer and a Custom result. `read_only` skips storage and receives a
Custom verdict. The agent can still write local state and evidence.

The [plan resolver](../crates/darcbench-agent/src/runner.rs) rejects empty,
duplicate or unknown selections. Read-only and Endurance restrict explicit
selections to their own module sets. Other explicit lists can include
external traffic even when the default plan has none. Review preflight for
the actual selection. Only Endurance accepts a duration override, from
2 to 1,440 whole minutes. Any explicit duration produces a Custom run.

### Calibration and sampling

The [shared harness](../crates/darcbench-core/src/harness.rs) starts CPU
and memory probes at one iteration or pass. It scales by a factor of 2–16
until a probe spans at least a quarter of the target or the calibration
bound is reached. Linear extrapolation chooses the count, capped at
16,777,216. Each metric keeps its chosen work across warm-ups, measured
repetitions and any extension. Worker failures can invalidate a probe or
repetition. The harness keeps measured durations below 20 ms and raises
`ValidationFailed`. Storage imposes additional operation and write limits.
Network uses fixed bytes. Static web uses a phase floor of 300 ms.

CPU 1.2.0 and memory 3.1.0 confirm each probe that crosses the quarter
target. Repeat the same batch once. If the second timer is below the
threshold or the larger timer exceeds twice the smaller one, take a third
reading and use the median. Otherwise use the arithmetic mean. Continue
the search if that estimate falls below the threshold. This rule limits
the effect of an isolated pause. Repeated stalls can still select a small
batch and expose fixed launch costs. The search uses at most 25 batch
sizes, each with up to three timers. Cancellation applies between probes.

The signed `context.calibration_probes` maps each key to ordered batches.
Each has an `iterations` count (passes in memory) and one to three
`elapsed_ms` values. The verifier replays the search, checks the frozen
count and accounts for every probe in the module and event clocks. Earlier
versions with a documented search expose only a lower bound of one quarter
target per uncapped count. The added `calibration_policy` comparison fact
separates results across this change. Metric definitions, warm-ups, sample
selection and scoring weights remain unchanged.
The [calibration study](experiments/2026-12-15-kernel-calibration.md)
reports the additional time, ambiguous CPU precision and sensitivity
to isolated and persistent scheduling stalls.

A profiled sample carries its phase, index, value and elapsed milliseconds.
The current bundle numbers measured repetitions from zero after warm-up.
Exclude warm-ups from the measured summary. In series where zero denotes
an unsuccessful attempt, exclude that attempt from positive-rate estimates
and retain the failure evidence when available. A missing metric, a failed
attempt and a measured zero have different meanings. Only some workloads
can retain an individual observation for every reported statistic.

### Statistics

The [statistics implementation](../crates/darcbench-protocol/src/stats.rs)
reports the median, arithmetic mean, extremes, sample standard deviation
and, where defined, the coefficient of variation (CV). The median of an
even sample averages the central pair. CV divides sample standard deviation
by the mean when its magnitude exceeds machine epsilon. Scoring combines normalized ratios geometrically.
The raw CV can influence stability even if the robust warning rule stays
silent.

- The median absolute deviation (MAD) is the median distance from the
  sample median, available from three samples. Relative scaled MAD is `1.4826 × MAD / |median|`.
  Instability requires both CV and relative scaled MAD to **exceed** the
  applicable bound. Older summaries can fall back to a relative interval
  or to CV alone.
- Where outlier detection applies, an absolute modified Z-score above 3.5
  flags an observation. The screen requires at least four usable samples
  and non-negligible MAD. Indices refer to the retained sample vector.
  Flagged values still contribute to the estimates.
- At six or more observations, the two-sided median interval uses order
  statistics chosen by exact binomial tails. At seven observations it spans
  the full range. Five observations cannot provide this finite 95% interval.
  Historical verification also accepts the earlier interval construction
  where applicable. A confidence interval for one median cannot describe
  run-to-run variation or establish a difference between two systems.

#### Verification when observations are absent

Only named producers can omit repetitions. A single service measurement
has its own contract. For multi-observation summaries the
[verifier](../crates/darcbench-report/src/evidence/summary.rs) checks
necessary conditions. With two or three observations the extrema and
median determine the sorted values. For larger samples let `a` and `b` be
the extrema, `m` the median, `u` the mean and `h = floor(n / 2)`.

- `n(u − a) ≥ b − a + h(m − a)` because at least one observation reaches
  the maximum and enough observations must sustain the median. An even
  central pair contributes exactly `2m`. Reflecting the data gives
  `n(b − u) ≥ b − a + h(b − m)`.
- The sum of squared deviations is at least `(u − a)² + (b − u)²`.
  It is at most `n(b − a)² / 4` since measuring around the midpoint
  cannot reduce it. Divide by `n − 1` for sample variance. The code works
  in standard deviations and allows for summation and underflow error.
- Check the reported CV, bounds on any MAD, order and support of the
  interval, and positions of any outlier flags. The flags on older
  summary-only records indexed the measured slice.

The six August bundles contain 27 such summaries. A regression test
changes ten properties per summary on disposable copies. The earlier
statistical check accepted all 270 cases. The new check rejects all 270
and accepts the originals plus 74,725 ordered samples with ties and five
scales from `1e-300` to `1e150`. A plausible summary still counts as
summary-only. Missing sample order, durations and values remain unknown.

### Dynamic repetition for CPU and memory

Since workload version 1.1.0 each CPU and memory metric in Standard and Deep
has one opportunity to extend. If CV and relative scaled MAD both exceed
0.15 after the base sample, the harness adds an equal measured batch with
the same work and no further warm-up. The maximum is 14 measurements in
Standard and 22 in Deep. Preflight allows for this cost. No other module
receives an extension. A Standard or Deep subset keeps this policy.

`context.sampling.extended` records the initial dispersion and extra count
for each extended metric. All measured repetitions feed the final median,
spread, outlier screen and warning decision. One unusually long stall or a
two-level series can have zero MAD and never trigger an extension.

The CPU and memory harness also reports an informational warning after
measurement when two separated bands appear. The screen uses at least
five consecutive positive values, at least a quarter of the observations
and at least two in each band, a maximum within-band ratio of 1.15 and a
minimum between-band ratio of 1.25. It counts transitions in time order.
The screen affects neither the schedule nor the verdict or score.
The [sensitivity study](experiments/2026-12-15-band-sensitivity.md)
explains why repeated switches alone do not justify more repetitions.

The [coverage study](experiments/2026-12-15-adaptive-coverage.md) derives
lower bounds of 97.49756% for 7 or 14 and 97.48168% for 11 or 22 under
continuous, independent, identically distributed observations with one
fixed population median. These are unconditional bounds for one metric.
In a simulated stationary series with lag-one correlation 0.8, containment
fell to roughly 64–66%. Treat the intervals as descriptive on a drifting
or serially dependent machine.

### Endurance cycles and retention

The historical design used 31 repetitions in a single pass. Endurance now
repeats the selected local modules on the Quick schedule, including fresh
calibration and warm-up each cycle. This exposes changes over time. There
is no public network transfer in the cycling set.

The default target is 60 minutes. Subject to progress, cancellation and
safety checks, the runner attempts at least two cycles. It starts another
only if elapsed time plus the mean elapsed time per cycle fits the target.
A slow second pass can exceed a short target. No progress ends the run as
failed. The [write budget](#resource-accounting) can also end it early.
Use actual cycles and timestamps in the evidence.

Endurance requires readable CPU affinity and visible quota controls. It
compares the ordered finite quota, period and optional burst values, even
when the tightest CPU rate stays constant. Checks run between cycles, on
the telemetry worker and around each module on its blocking coordinator.
These are discrete observations. See the [allocation experiments and
limits](experiments/2026-12-15-endurance-allocation.md).

Single-pass profiles keep the original worker count and retain measurements
when allocation changes or becomes unreadable. The coordinator checks CPU
affinity and visible budgets before and after each attempt. The one-second
sampler checks the visible budget chain during the attempt. The first
observed discrepancy adds a module-level `validation_failed` warning.
A completed attempt with this warning is degraded. Failed and cancelled
attempts also keep the warning. A read spanning a module boundary cannot
locate the affected attempt. Short changes between reads or individual
worker moves can escape detection. The observer's own affinity cannot
establish the placement of its peers.

The inventory field `cpu.logical_cpus` and the doctor fields
`effective_cpus` and `worker_limit` describe the worker plan. Compare them
with `affinity_cpu_count` for scheduling placement and `proc_stat_cpu_count`
for the scope of system counters. A fractional CPU quota is time over a
period. A worker can run for part of a period. The CPU budget array lists
finite constraints from leaf to visible root. An empty array means no
visible finite limit. A missing array can also indicate a legacy report or
a failed read. Inspect the inventory gaps before interpreting it.

The [sustained calculation](../crates/darcbench-scoring/src/sustained.rs)
works in the following order.

1. Form the union of IDs with a `Completed` or `Degraded` result anywhere.
   A complete cycle has a result in one of those states for every ID in
   that union. A module that always fails never enters it. Check coverage
   of the requested plan separately. The regular score uses the last
   complete cycle, falling back to cycle zero when there is none.
2. Require at least two complete cycles for retention. With `n` complete
   cycles take the first and last `max(1, floor(n / 3))` of those cycles.
   Two through five complete cycles give just one cycle per endpoint.
3. For each module and metric, take the median of finite positive cycle
   values available in each window. Require a value in both. Divide the
   closing median by the opening median for a higher-is-better metric and
   invert the ratio for a lower-is-better metric.
4. Take the unweighted geometric mean of usable ratios. The Sustained
   Performance Score is `1000 × min(1, retention)`. Decline means retention
   strictly below 95%. No usable pair means no retention estimate.

For example, a 30% loss in one of ten otherwise unchanged metrics leaves
aggregate retention near 96.5%. Inspect each ratio, the weakest metric,
variation within cycles and measurements after the last complete cycle. A
partial cycle can contain a valid observation for one module followed by a
cancelled attempt with no measurements. That observation remains useful
even when excluded from retention.

### Performance dips by cycle

An early and a late median can match even if performance fell in between.
With at least nine complete cycles the report uses the same first third
as retention, rounded down, as a baseline of at least three observations.
It compares each later complete cycle separately, including cycles in
the final third. The ratio is the cycle median divided by the baseline
median. Invert the ratio for a lower-is-better metric. Count only ratios
strictly below 0.95. A value of exactly 0.95 ends a streak.

This check covers comparable CPU, memory and storage series with retained
repetitions and a recognised sampling schedule. A usable value must be
present in every opening cycle and at least one later cycle. A missing
later value or an incomplete cycle breaks a streak and contributes
nothing to the denominator. Count consecutive cycle IDs, without
interpolation. Report the earliest tie for the lowest ratio and for the
longest streak. A flag identifies series with a degraded contribution.

Count the same later cycles twice more. For the first count at least
one measured repetition must fall below the same threshold. For the
second every measured repetition must fall below it. Include flagged
repetitions and any extra measurements. Exclude warm-ups. A cycle
contributes at most once to each count, regardless of its sample size.
A longer series has more chances to contain one low observation. In a
single-sample series both checks coincide with the cycle median.

The lowest point and streaks use cycle medians. Neither cycle count nor
streak length measures elapsed time. Related cycles need not be independent.
The check does not establish a cause or change the score, verdict, sample
count or stopping rule.

### Matching telemetry to cycles

For cycling plans, signed `telemetry.cycle_windows` records the zero-based
cycle and the half-open interval `[start, end)` of telemetry ticks for that
cycle. A range can be empty or cover only the observed part of the last
cycle. Validate the original readings against the corresponding event log.
The coordinates give sample positions, with no implied duration per sample.

The sampler appends a reading and then emits its event before collecting
another. At the first queue event in a cycle, the start coordinate can be
at most one beyond the number of telemetry events seen. At the last module
terminal event, the end coordinate must cover all telemetry events already
seen. A point can be pending emission at a boundary. The verifier enforces
these bounds and ordered, disjoint windows. Events alone cannot recover
the exact assignment of a point racing a boundary.

The diagnosis uses the same opening and closing **complete cycles** as
retention. Temperature and frequency are point readings. Exclude CPU
intervals that can cross a cycle boundary from its steal mean. The
initial interval and any recovered delta beginning before the cycle
are excluded. Older logs lack `cpu_interval_ticks` and only the first
interval can be identified. Treat a decrease or inconsistent delta in
the [kernel's cumulative CPU counters](https://docs.kernel.org/filesystems/proc.html#miscellaneous-kernel-statistics-in-proc-stat)
as unavailable. An endpoint needs at least two usable values for a signal
and at least one in every selected cycle. Means weight valid ticks equally,
so a longer cycle may contribute more. Missing readings or invalid ranges
can leave the comparison undetermined. Historical explanations without
these coordinates may compare thirds of telemetry ticks.

The report flags a frequency fall of at least 5%, a temperature rise of at
least 5 °C, a steal increase of at least five percentage points or closing
steal of at least 5%. Steal standard deviation of at least three percentage
points and observed cgroup throttling use the full run, including incomplete
cycles. A cgroup can contain other processes. Earlier hypotheses included
thermal or power limits, burst credit exhaustion and competing tenants.
The [historical re:Post discussion](https://repost.aws/questions/QU2Ss4A4MMSFarFCBgr3dWuQ/how-to-resolve-very-high-cpu-steal-time-on-a-t3-large-instance-without-using-dedicated-and-reserved-instances)
is anecdotal. A signal alone cannot distinguish those causes.

The [diagnostic study](experiments/2026-12-15-sustained-diagnostics.md)
includes the interrupted-cycle example and a separate descriptive screen
for short series. At five or more positive measurements that screen uses
`max(2, floor(n / 3))` observations per end. It also checks large gaps and
repeated switches. These derived diagnostics leave signed scores unchanged.

## 3. CPU

[`cpu.mixed` 4.0.0](../benchmarks/cpu/cpu.mixed.json) measures five
independent kernels with a single worker and with the effective thread
count. For each shape divide the work per iteration times iterations per
worker times workers by elapsed seconds.

| Kernel | Work credited per iteration and worker |
|---|---|
| `crypto_sha256` | SHA-256 over 1 MiB |
| `compress_deflate` | 0.5 MiB of input at DEFLATE level 6 |
| `json_roundtrip` | One serialization of 64 records and parse of their pre-encoded equivalent |
| `integer_sort` | Refill and sort 262,144 unsigned 64-bit elements, or 0.262144 Melem |
| `float_matmul` | Double-precision 128 × 128 product, counting 4.194304 MFLOP |

The original 1.0.0 design used deterministic corpora. Reference vectors
pin the SplitMix64 generator and `CORPUS_SEED`. The compression test bounds
compressed size to 15–75% of the input. The kernels expose results to
`black_box`. Version 1.1.1 checks execution failures, worker checksums and
timer progress before crediting work. The [CPU evidence study](experiments/2026-12-15-cpu-evidence.md)
also reconstructs 600 historical 1.0.1 rates from six signed runs.
In 1.1.2 the agent fixes the worker count from the signed inventory.
The report records host features relevant to SHA-256 dispatch. Eligibility
alone cannot establish which instructions the processor executed. From
1.2.1 the fingerprint includes the complete runtime feature map. For
CPU 1.1.1 through 1.2.0 the reader verifies the original fingerprint and
uses the separately signed map to derive an equivalent comparison key.
Missing observations leave the comparison unresolved.

Version 2.0.0 changes the JSON output allocation policy. The deterministic
document is encoded once during setup. For each timed operation each worker
reserves a new byte vector of that reference length, writes the entire
document again and parses the pre-encoded reference. The encoder rejects
a size mismatch or unexpected growth. The output allocation, serialisation,
parse and destruction are all timed. Growing from a small starting capacity
could trigger repeated page allocation under the static allocator, making
equivalent batches run at different rates. See the
[allocation experiment](experiments/2026-12-29-json-allocation.md).

Version 3.0.0 retains the exact encoded bytes. The encoder uses an owned
product page and the decoder reads all fields of the independent reference
into 64 contiguous typed records. String slices borrow the reference. The
fixed input has no escaped string content requiring a temporary owned copy.
Missing, extra or mistyped fields and a different record count fail the
operation. The decoder allocates the record vector once per operation.
This measures a typed API path. It does not represent the allocation costs
of constructing a general-purpose JSON tree for an unknown schema.

Version 4.0.0 keeps this schema, input, operation count and byte sequence.
Each worker reserves 16 KiB on its stack per batch and rewrites exactly
the reference length on every iteration. An oversized document, a short
write or an unexpected trailing byte fails the operation. The parser fills
a fixed array of 64 typed products on the stack and checks the page and
total. Both shapes time the same code, including scratch initialisation.
This removes the two large heap requests per iteration from version 3.
The complete agent still retains evidence as the run progresses.

Keep CPU 1.x, 2.x, 3.x and 4.x results separate. The scoring formula and
provisional anchors remain unchanged.
Physical qualification of the new workload needs fresh reference runs.

A common wall interval includes worker creation, launch skew, scratch
allocation and joins. Workers run independent copies without a start
barrier or CPU pinning. This measures aggregate throughput. The single
worker may migrate. Above one worker the reported scaling efficiency is
the arithmetic mean across kernels of `multi / (single × workers)`. Values
below 0.5 prompt an informational warning. SMT sharing, quotas, scheduling,
memory traffic and frequency changes can all affect it.

For `cpu.mixed@4.0.0`, the saved review also pairs **each kernel**
within each observed cycle. Divide the median timed multi-worker rate by
the median timed single-worker rate. Report the median of the cycle
ratios, their observed minimum and maximum, and the median ratio divided
by the logical worker count. A 2× speedup at four workers gives 50%
efficiency. This quantity has no upper cap. It does not measure utilization
or predict performance at other worker counts.

The optional affinity topology gives the number of permitted logical CPUs
and distinct cores in the reported topology. The same four workers can
run with four cores available or with two cores and their hardware
siblings. A quota can further restrict the CPU time available to those
workers. Keep the allocation with the results. These counts describe
the scheduler's choices. They cannot establish actual placement, physical
ownership or hardware topology behind a virtual machine.

Both series need at least three positive timed samples. The review
requires one result for every observed cycle starting at zero, the same
worker count above one and consistent CPU settings. Cycling reviews also
require complete comparison facts for this module. A CPU
`validation_failed` warning, including a detected allocation change,
withholds the scaling table. Other degraded CPU cycles stay in the
description and the review counts them explicitly.

For each sorted series, replace up to one reading with any positive value at fixed sample
count. Each central rank can move by one place in either direction.
The lowest possible median equals the median after excluding the two
largest values from the original series. Excluding the two smallest
gives the highest. Apply these changes independently to both series in
each cycle. Divide low multi by high single for the lower bound and
high multi by low single for the upper bound, then take the median
across cycles on each side. The resulting interval describes sensitivity
to these replacements. It has no probability interpretation and never
changes scoring, validation or the recorded samples.

With the locked `sha2` 0.10.9 defaults the x86 accelerated path checks SHA,
SSE2, SSSE3 and SSE4.1 together. AArch64 acceleration requires the optional
`asm` feature absent in this build. `context.isa_dispatch` describes
eligibility. Hardware flags and instructions visible in a binary cannot
establish which path executed. In the [archived sensitivity calculation](experiments/2026-12-15-adaptive-coverage.md#sha-256-sensitivity-in-the-archived-runs),
multiplying both SHA rates by seven while holding everything else fixed
raises Compute by 47.58%. This is a hypothetical perturbation of ten
equally weighted historical inputs. It supplies no hardware speedup estimate.

## 4. Memory, storage, network and applications

### Memory

[`memory.bandwidth` 4.0.0](../benchmarks/memory/memory.bandwidth.json)
reports single and multi sequential read, fill, copy, triad, random gather
and cache read plus a single dependent-load latency. It counts useful
payload. A read, fill or gather counts one stream, copy two and triad
three. Gather visits each `u64` through a sequential `u32` index stream
whose bytes are excluded. These figures cannot establish DRAM transactions,
cache misses or writeback traffic.

The randomized mapping forms one cycle using Sattolo's algorithm. The
dependent chase follows 65,536 `u32` links per pass and carries the cursor
through probes, warm-ups and measurements. A chunk can wrap or cover only
part of the mapping. Slots share cache lines. The reported nanoseconds per
step include instruction and address translation costs.

The single buffer targets four times the largest reported cache on the
first CPU in the allowed set, initially
clamped to 32–512 MiB. The parallel shape targets the same aggregate and
at least four times L2 per worker before its 512 MiB per-worker ceiling
and shared budget. The cache scan targets half L2. Assumed LLC and L2
sizes are 32 MiB and 256 KiB respectively when topology is unavailable.
An aggregate below twice LLC or a slice below twice L2 raises a warning.

Since version 3.1.2 the agent separately checks the L2
and highest data or unified cache on every CPU allowed to the coordinator.
Each sharing group contributes its full size even if only one of its CPUs
is allowed. For W workers, sum the W largest last-level caches or all of
them if fewer are available. This is a simultaneous placement scenario.
CPU quotas constrain time and can limit W. They do not select a socket.

The agent flags a single stream smaller than twice the largest eligible
LLC or L2. Multi must reach twice the simultaneous LLC capacity in total
and twice the largest L2 per worker. A cache probe larger than the smallest
L2 share also raises a flag. Divide each L2 size by the smaller of W and
the number of allowed logical CPUs sharing it. Any flag degrades the
module. Incomplete coverage degrades it and withholds the comparison
fingerprint. The compressed sharing groups enter that fingerprint.
Earlier contracts remain verifiable without these observations.

A probe equal to the smallest modeled L2 share leaves no space for other
data under that assumption. The terminal, dashboard and HTML report call
out equality using the recorded byte counts before any unit conversion.
Equality has no effect on warnings, eligibility or scoring.

Use `doctor --json` for a preview and `report --diagnostics` for the
recorded plan by cycle. Changes in available memory can affect sizing
between the two commands. Cache checks cannot establish where workers
ran, whether they migrated, how many bytes reached DRAM or how much
capacity other tenants used. See the [six host previews and eight
controlled guest runs](experiments/2026-12-15-memory-domains.md).

The three live triad buffers together receive at most one quarter of
effective available memory. The agent rejects a host estimate above physical
capacity, a finite cgroup cap without a usage estimate, and remaining bytes
without a cap or above it. Version 3.1.1 checks live headroom at module
entry and before preparing each shape. The latter check includes payload
buffers and both index arrays during permutation construction. It runs
on the coordinator outside the timer. If the next shape no longer fits
or availability becomes unknown, stop the run with the original plan.
Earlier sample events stay in the signed prefix. No smaller replacement
workload is substituted. A further change after a check can still affect
an allocation.

Since 3.0.1 the agent fixes workers from the signed inventory and records the
shared buffer budget before selecting the sizes of the individual shapes.
The 4 KiB minimum per buffer requires at least 48 KiB of headroom per
worker after planning reserves. In version 4.0.0 let `A` be the smaller of
the observed host availability and any visible cgroup headroom, in bytes.
Let `E` be the projected resident evidence for the selected plan. The
agent sets `R = max(floor(A / 16), E)` and fixes the working-buffer budget
at `floor(max(A - R, 0) / 4)`. Evidence is one source of growth. The two
allowances overlap. The former cap of 32 MiB on the fractional allowance
could leave less than 0.4% margin on larger machines. This change affects
budget-limited working sets. Keep v3 and v4 measurements separate.

The signed plan records `evidence_reserve_bytes` and `budget_bytes`.
The verifier reconstructs the forecast from the requested module versions,
repetition schedules, pass duration and cycle target. It checks the actual
storage fixture when available. If a run ends before storage, a bundle
alone permits one to four seconds for the initial fill. Event replay
subtracts the other selected modules' fixed scratch allowances from the
signed footprint. It checks the resulting fixture size, fill time, plan
duration and peak even when the storage attempt never starts.
The [forecast cases](../benchmarks/memory/reservation-v4.csv)
cover all eleven modules, including single-pass and Endurance estimates.
The forecast is an allowance and cannot predict other activity. The
independent live checks remain in force.

The kernel's fallback buffer budget for missing availability is
96 MiB per worker up to 384 MiB. Thread stacks and allocator overhead are
extra. A preflight estimate cannot reserve memory.

The coordinator prepares and measures both single-worker shapes. With
more than one worker, separate unpinned teams prepare and measure buffers.
After all workers launch, the interval spans the earliest kernel start
through the latest finish, including scheduling gaps. A finished worker
can be joined while another still runs. The timer excludes preparation,
launch and any final join delay after the last finish. Version 3 corrects
a coordinator clock that could start late.

NUMA placement remains uncontrolled. In the [first-touch study](experiments/2026-12-14-memory-numa-first-touch.md),
single latency was 89.77, 112.67 and 90.70 ns in versions 1.1.0, 2.0.0
and 2.0.1 respectively. The last variant ran as a follow-up. Its multi
read, copy and triad ratios against 1.1.0 were 4.259, 0.596 and 0.864.
The mixed directions and uncontrolled placement preclude a causal or
per-socket estimate. Compare only matching workload versions and plans.

A separate [paired copy study](experiments/2026-12-15-memory-workers.md)
found lower within-run CV in nine of twelve pairs with persistent workers.
Median scaled relative MAD increased and both pass count and throughput
changed substantially. Persistent workers remain diagnostic-only.

**The production minimum remains one calibrated kernel pass.** The
historical H3 single gather took 480.9 ms in Quick and 485.8 ms in Deep,
with CVs of 5.69% and 3.94%. The prior local experiment with twelve pairs
found insufficient evidence to raise the minimum from one pass to two.
See the [memory kernel study](experiments/2026-12-15-memory-kernel.md)
for its limits. The bounded characterization tool can change the floor
for one kernel. The normal agent exposes no such override.

### Storage

[`storage.mixed` 4.0.0](../benchmarks/storage/storage.mixed.json) uses
a private regular file sized from 292 MiB to 2 GiB on admitted runs.
The planner clamps the proposed size to at least 64 MiB. A fixture of
`k` whole MiB must leave at least 2,048 MiB and fit in one eighth of the
available space. Before the upper cap applies, that requires
`2,048 + k ≤ free_MiB < 8 × (k + 1)`. The first solution is 292 MiB at
2,340 MiB of available payload space after the directory allowance.
Raw block devices and
existing fixtures are ineligible. The module rejects symlinks, creates the
file exclusively with mode 0600, unlinks it immediately and verifies the
open descriptor. It rechecks the one-eighth free-space limit and a 2 GiB
reserve, fills deterministic high-entropy data, synchronizes it, checks
length and reads back the first and last 4 KiB. This checks the edges only.
A crash between creation and unlink can leave an empty entry.

Version 3.1.2 adds comparison evidence without changing the timed work.
Before filling and after the last shape the agent matches the file's
[descriptor mount ID](https://man7.org/linux/man-pages/man5/proc_pid_fdinfo.5.html)
and device number against [mountinfo](https://man7.org/linux/man-pages/man5/proc_pid_mountinfo.5.html).
Only matching observations with a known filesystem can supply a mount
record. It keeps allowlisted per-mount and superblock options separately.
Paths, sources, mount IDs and arbitrary option values stay private. The
memory guard always uses the descriptor's filesystem magic.

For selected single-device filesystems the agent follows the
[sysfs block link](https://docs.kernel.org/filesystems/sysfs.html)
to a recognized disk or partition. The signed extent records its visible
disk name and size, partition number if present, byte offset and length.
The disk must have one matching inventory entry. The extent must hold
at least eight fixture lengths and leave the 2 GiB margin. This is a
necessary check. Available space is checked separately on the open file.
A visible XFS [log or realtime device](https://github.com/torvalds/linux/blob/v6.8/fs/xfs/xfs_super.c)
or explicit external journal option prevents a single-device binding.
An [ext4 external journal](https://docs.kernel.org/filesystems/ext4/journal.html)
may be absent from mountinfo. The agent does not read raw superblocks.
A policy or extent
change blocks direct comparison. An unresolved target, including older
storage workloads, withholds comparison and cross-cycle storage retention.
Signed metrics and score arithmetic remain available. This scope covers
Linux-visible mounts and logical disks. It cannot establish physical
media identity, backing caches, every filesystem option, changes between
observations, remapping under a stable name or a cloud provider's topology.

Version 3.1.3 adds a narrow [Linux MD](https://docs.kernel.org/admin-guide/md.html)
case. An unpartitioned MD RAID1 volume using metadata 1.2 can bind to two
in-sync slots on different visible disks. Members may be whole disks or
partitions. The logical capacity of the mirror counts once. The signed
device records the ordered member extents, data offsets, usable lengths,
metadata format and optional internal bitmap chunk size. The array and
both parent disks must match unique inventory entries. Both observations
must show a complete array with no pending recovery, active resynchronisation,
reshape or reported mismatches. The normal clean and active states can
alternate during writes.

Changing the layout or bitmap policy changes the comparison facts.
Unknown, incomplete or unsupported stacks retain the available evidence
without a device binding. Examples include device mapper, other RAID levels,
file-backed bitmaps, overlays and network filesystems. The agent never
configures an array. These snapshots cannot prove the two copies agree,
identify physical drives behind virtual slots or rule out an intervening
resynchronisation. Review independent host evidence for calibration.

The module requests [direct I/O](https://man7.org/linux/man-pages/man2/open.2.html)
and probes an aligned read. A disclosed buffered fallback, memory-backed
filesystem or unidentified filesystem degrades the result. Caches below
the filesystem, deduplication, flash write buffers and repeated offsets
can still affect the outcome.

| Shape | Measured work |
|---|---|
| Sequential read and write | 1 MiB blocks at QD1, MiB/s |
| Random read and write | 4 KiB blocks at QD1 and QD16, IOPS |
| Mixed random | 4 KiB at QD16, targeting 70% reads per draw, IOPS |
| `latency_fsync.mean` | Elapsed ms per random 4 KiB write followed by `fdatasync` |
| Read and write p99 | Duration around each synchronous 4 KiB QD1 I/O call |

QD16 uses sixteen synchronous jobs with disjoint block stripes and at
most one outstanding operation per job. The OS and device determine
actual overlap. Throughput and write-plus-sync elapsed time include worker
setup and joins. The [Linux synchronization contract](https://man7.org/linux/man-pages/man2/fsync.2.html)
allows data synchronization to omit some metadata. A write plus data sync
cannot isolate barrier cost or prove power-loss durability. Ordinary QD1
write p99 has no per-write sync.

**Repetition sizing in 4.0.0.** Each step times three equal probes and uses
their median. All probes share one allowance. Stop when the median reaches
one quarter of the target or the allowance cannot fund three doubled
probes. Scale to the target in whole synchronous batches. The
[calibration experiment](experiments/2026-12-30-storage-calibration.md)
gives the exact steps, rounding and stop conditions.

Before starting warm-ups, request at least 100 operations for a QD1
random read or write when the last median predicts 100 operations will
fit within four target windows. Quick can therefore spend more than
200 ms on a repetition. This is a projection, never a wall-time guarantee.
A slower projection keeps the shorter count and omits the p99. All
repetitions use the chosen count. There is no extension or retry after
observing the measured data. Start a new storage baseline for version 4.

Each measured repetition needs at least 100 observations for a published
tail. Select one-based rank `ceil(0.99 × N)` in each and report the median
of those p99s. At 100 observations a single slowest request can disappear
from the statistic. A pooled p99 may differ substantially. Counts and ranks
survive in `context.io_counts`. Individual operation timings do not.
Version 3.1.1 retains diagnostic QD1 random read and write p50, p95 and
p99.9 from 2, 20 and 1,000 observations respectively, with nearest ranks
and tie counts for each measured repetition. A nonpositive p99 cannot
supply a rate or a published tail. A p99 CV above 0.60 prompts an
informational warning. There are no per-sync percentiles.

The online write check compares the first and last thirds of measured
repetitions, using `floor(n / 3)` per end and inverting the sync-cost
ratio. A ratio below 0.70 flags deterioration. With five measurements this
screen uses just the first and last values. The general report uses a minimum
of two repetitions at each end. It displays the two estimates together for
these writes and flags disagreement in direction or at the 70% threshold.
The wider diagnostic is descriptive and cannot change the warning. With
seven or eleven measurements the window widths agree. Short runs cannot
establish steady state on an SSD. Version 2.0.0 used the earlier fixture and timing
rules. The [storage study](experiments/2026-12-15-storage-evidence.md)
maps the new work to the [fio definitions](https://fio.readthedocs.io/en/latest/fio_doc.html)
and the [I/O verifier study](experiments/2026-12-15-io-validation.md)
tests deterministic accounting. Neither study establishes hardware parity.

### Network

[`network.transfer` 4.0.1](../benchmarks/network/network.transfer.json)
measures two HTTPS speed-test services from a
[compiled list](../crates/darcbench-modules/src/network_endpoints.rs).
The [MySygnal API](https://mysygnal.net/api-docs) supplies
`GET /api/speed/ping` and `GET /api/speed/down?bytes=N`. The
[Speeed API](https://speeed.com.br/en/api) supplies only `GET /ping`.
Hosts, ports and paths are fixed. Both services can observe the source
IP, time and workload user agent. No inventory, run ID or results are
included. Both may use Cloudflare, so two names cannot establish
independent routes. Review the privacy policies of
[MySygnal](https://mysygnal.net/privacy) and
[Speeed](https://speeed.com.br/en/privacy) before a run.

**Request budget.** A run makes one preparation request. Each of `N`
repetitions including warm-ups makes two timing probes, one download and
one group of four downloads. Reserve 64 KiB per request from the 512 MiB
decrypted HTTP response allowance. Divide the remainder by `5N`, floor
to bytes and clamp each stream to 1–8 MiB. Requests, DNS, TLS, transport
overhead and read-ahead can add to metered traffic.

| Workload | N | Timing probes including preparation | Downloads | Payload per stream | Minimum pacing |
|---|---:|---:|---:|---:|---:|
| Custom with Quick timing | 6 | 13 | 30 | 8,388,608 B | 18 s |
| Standard | 9 | 19 | 45 | 8,388,608 B | 27 s |
| Deep | 14 | 29 | 70 | 7,576,897 B | 42 s |

Default Quick, Standard Local and Endurance exclude this workload.
No run can request more than 70 downloads. Before every download group
including the first, wait 600 ms per stream outside the measurement.
For serialized runs, at most one group of four can already be in progress
and at most 100 more requests can complete their pacing in 60 seconds.
Other clients behind the same public IP can still exhaust the published
120-request shared limit. Check [MySygnal terms](https://mysygnal.net/terms)
and [Speeed fair use](https://speeed.com.br/en/terms). No retries or redirects.
An unsuccessful preparation or any observed HTTP status other than 200
stops the module. Concurrent requests can already be in flight. Failed
or cancelled attempts retain a partial byte count when the budget exists.

**Phase timings.** Time system resolution, TCP connect, a fresh TLS
handshake and the request through the first plaintext read separately.
Use native trust roots, one HTTP/1.1 request per connection and disabled
TLS resumption. Timing probes require a complete HTTP 200 status line.
The 60 s request deadline covers DNS through the final read. A blocking
resolver can return late. Such answers cannot supply timings. TCP connect
can block for 10 s. Established sockets poll cancellation at most every
250 ms during waits. This does not bound scheduler delays.

DNS and TCP connect use a median across responding endpoints per
repetition. TLS and first byte use the throughput endpoint alone.
Despite the `.mean` suffix, report the median over successful measured
repetitions. Jitter is the median of per-endpoint sample standard
deviations, each from at least three measured connect times. Resolver
caching, address selection, anycast, route changes and remote load all
matter. A resolved IPv6 address alone establishes no connectivity.
Requests use IPv4 when a name has both families. Since 4.0.1 they use IPv6
if the kernel has no route to the IPv4 address. The route is looked up
between the DNS and connect timings and sends no packet.
Endpoint slots and actual address families survive in the attempts.
A stable slot and family still cannot identify an edge or a route.

**Download rates.** Accept a single matching `Content-Length` or a
complete [HTTP/1.1 chunked body](https://www.rfc-editor.org/rfc/rfc9112.html#section-7.1)
without extensions or trailers. Require identity encoding and exactly the
requested payload. Headers can span reads. Opening payload delivered
through the last header read counts for completeness and budget but
contributes no timed bits. Headers and chunk framing consume the 64 KiB
overhead allowance. For every requested stream require at least 512 KiB
of timed payload and 5 ms of body transfer shared by all streams. Divide
the timed payload bits by the full span from the first timed body start
to the last completion. A shared interval does not guarantee sustained
concurrency throughout that span.

Each timed metric requires three good measured repetitions. An unusable
measured download degrades the module even when enough other attempts
succeed. Inspect all attempts before interpreting the surviving rates.
The diagnostic Network category uses `download.single` and `download.multi`.
In `dbs/0.3.0-dev` Network has no influence on Total, including the cap,
balance and stability calculation. An incomplete network attempt can still
make a Standard or Deep run partial.
These application rates include client and service costs. They cannot
isolate a link bottleneck. Loss, upload and separate IPv4 and IPv6 scores
are outside this workload. The [TLS design](adr/0011-network-tls-client.md)
and the [offline transport study](experiments/2026-12-15-network-transport.md)
describe the limits. Historical 3.0.0 verification preserves its four
endpoints, single-read header policy and acceptance of disjoint streams.
Versions 3 and 4 cannot be compared as the same workload.

**Interface context.** `environment.network.primary_interface` is a hint
from the visible IPv4 main table. The collector requires a zero destination
and mask, checks the [Linux route flags](https://github.com/torvalds/linux/blob/v6.8/include/uapi/linux/route.h#L46-L56)
and considers the [lowest metric](https://man7.org/linux/man-pages/man8/ip-route.8.html).
An on-link default can have no gateway. A rejected best route or competing
best devices leaves the hint absent. Only the speed of a resolved
interface contributes link information to the inventory digest.
The [procfs listing](https://github.com/torvalds/linux/blob/v6.8/net/ipv4/fib_trie.c#L2808-L2868)
can expose only one next hop of a multipath route. IPv6, policy rules,
tunnels and provider routing can all produce a different path. A mismatch
between reported application rate and interface speed calls for an
investigation. Retain the observation and its timing evidence.

### Static web

[`web.static` 2.2.0](../benchmarks/web/web.static.json) starts an HTTP/1.1
origin on `127.0.0.1`. The closed-loop capacity client uses the effective
thread count clamped to 2–64 connections. It measures 1 KiB keep-alive
requests, new plaintext and full TLS connections, and 64 KiB and 1 MiB
payload throughput. TLS uses a per-run certificate trusted by this client.
Earlier HTTP/2, HTTP/3 and compression proposals remain outside this module.

The capacity clock includes worker launch. A measured window with zero
successes and zero errors means no request was dispatched. Keep that
window and require a metric-specific `GeneratorSaturated` warning from
2.0.1 onward. Failed requests are counted separately. Warm-ups do not
enter either count. The verifier also flags empty windows in signed 2.0.0
runs without changing the original scores. For example, three rates of
4,000 connections/s and two empty windows give a positive-only CV of
zero. That series cannot support a retention comparison. If the missing
dispatch affects small-object capacity, withhold the derived latency
comparison too.

The separate open-loop latency phase uses twice the connection count.
Start at one quarter of median small-object capacity. Up to five probes
can reduce the offered rate by halving it after saturation. Time each
successful response from its scheduled arrival to limit coordinated
omission, following the principle described by [wrk2](https://github.com/giltene/wrk2).
Report mean and p99 per repetition and take the median of each series.
Keep successful counts, errors and dispatch delays. Three positive measured
values are required to publish a series. Fewer than 100 successful responses,
request failures and generator saturation have separate warning checks.

From 2.1.1, if a measured window has successful responses and its mean
or p99 is zero, withhold the affected series with a metric-specific
`ValidationFailed` warning. A clock can fail to resolve an interval.
Preserve the window, ranks and response sum. For example, 149 observed
zeros and one 150 ms response give a 1 ms mean and a zero p99. The mean
remains available. Earlier 2.x results keep their original arithmetic
with a separate verification finding. Four repetitions at 1 ms and one
unresolved window could otherwise leave a CV of zero on the four positives.

For the latency phase, `GeneratorSaturated` degrades the module if any
of these conditions holds in a measured repetition.

- More than 5% of requests are already late when picked up by a worker.
  Count delays exceeding both one period and 1 ms.
- Mean dispatch delay exceeds both half a period and 1 ms.
- Fewer than 95% of scheduled requests complete successfully.

All failed responses can trigger the third condition even when the
generator dispatched on time. Late pickups do not prove that every
connection was busy. Process CPU includes the origin and can exceed
100% of one core. The [I/O evidence study](experiments/2026-12-15-io-validation.md#web-capacity-and-latency)
details the 5% tolerance and reconstruction limits. Both ends compete for
the same CPU, caches and memory. Large payloads can be dominated by local
copies. No physical network link is exercised. `web-target` and `web-drive`
are separate tools for an external client, outside the scored loopback
experiment. For each external session the target reserves at most 512 MiB
of object bodies across all clients. A failed write retains its reservation.
The reserved amount can exceed the payload delivered and excludes protocol
overhead. See [load generation](adr/0012-load-generation.md) and the
[external session limits](THREAT-MODEL.md#t-expose--the-benchmark-origin-reachable-by-strangers).

#### Clock evidence

Starting with 2.2.0 the same process clock also brackets every capacity
repetition, including warm-ups. The two reads sit outside the existing
throughput timer. The verifier checks that the elapsed nanoseconds explain
the reported seconds, then reconstructs CPU percentage from both clock
deltas. An unavailable CPU delta requires two explicit nulls and a
metric-specific informational warning. A recorded zero remains distinct
from a missing reading.

For each of the five shapes, sum process time across **all** measured
windows and divide by their combined elapsed time. Multiply by 100 to
express CPU usage relative to one fully occupied core. When every window
has a positive CPU delta, at least one successful request and no failures,
also report total CPU microseconds divided by all successful responses.
This covers client, origin and the remaining process threads. It cannot
separate memory copying from HTTP processing or estimate user latency.
The body volume counts successful responses times the fixed object size
once per response. Protocol bytes and failed transfers are excluded.
These diagnostics have no score weight.

In a saved dashboard recording, open **HTTP work per response** for the
cycle you are reading. Two fully occupied logical CPUs add up to 200%.
The CPU column counts work across threads.
Latency measures elapsed time for a request at the offered load. Use a
separate network measurement for bandwidth to another host.

To check sensitivity to local copying, keep the origin, route, HTTP
header, object size, concurrency, connection policy, buffer size and
measurement window fixed. Compare a client that reads the complete body
into a reusable buffer with a client that also copies it into an
object-sized destination. Check that the compiler retains the copy.
Track successes, errors, receive calls and process time on each side.
Alternate the order across fresh processes and compare paired rates
within a machine. A control that discards data in the kernel changes
what reaches the application. Its rate cannot replace the throughput
metric or identify the fraction of time spent copying.

Starting with 2.1.0, each open-loop latency repetition records the
elapsed window in nanoseconds, including backlog drain, and the
whole-process CPU delta from
[`CLOCK_PROCESS_CPUTIME_ID`](https://man7.org/linux/man-pages/man3/clock_gettime.3.html).
CPU reads bracket the wall window. This is the sum across process threads.
The verifier reconstructs successful requests per second and
`100 × process CPU seconds / elapsed seconds`. An unavailable or decreasing
counter yields two null CPU fields and an informational warning. The
external session protocol requires numeric CPU time as a percentage.
Its driver checks the clock before sending a phase and cannot submit a
phase with an unavailable delta.

Previous versions read [process ticks](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html)
at a fixed 100 ticks per second. Stored percentages remain historical
context. Signed records without the two independent durations do not
acquire a reconstructed CPU measurement.

Run `python3 -I scripts/study-web-clock.py` to check clock resolution.
On the development host, 32 windows of 300 ms with about 2 ms of
process work each used alternating read order. Two `getrusage` calls
bracketed each endpoint with a 2 µs allowance for rounding on the
delta. At 100 Hz, 24 tick deltas were zero and all 32 fell outside
the reference interval. Median distance to that interval was 2.048 ms.
The process clock returned 32 positive deltas inside the intervals.
This checks resolution under light activity. The clocks can share
kernel accounting and this experiment cannot certify absolute accuracy.
The [paired Web study](experiments/2026-12-15-web-latency.md) reconstructs
120 windows with the new clock and examines the sensitivity of the p99
to the number of responses.

### PHP and Node.js

[`php.runtime` 2.0.2](../benchmarks/web/php.runtime.json) measures JSON
encode and decode, array work, template rendering, SHA-256, bcrypt at
cost 8 and process startup. Record PHP version, CLI SAPI, OPcache and
thread-safety settings. These CLI measurements cannot predict a production
FPM pool, a web server integration or an application's cache hit rate.

[`node.runtime` 4.0.1](../benchmarks/web/node.runtime.json) measures JSON
stringify and parse, server-side rendering, hashing, asynchronous file I/O,
loading a generated 64-module tree and process startup. The loader clears
its require cache. Since 4.0.0 the tree is written before the clock starts.
Previous versions timed those 64 file writes once per repetition. No package
installation is timed. Check Node, V8 and JIT settings. A fresh process for
each repetition limits what these tests can establish about a long-lived
warmed-up service.

Both modules use [vetted absolute interpreter paths](adr/0013-executing-a-discovered-runtime.md),
fixed arguments, a cleared environment and private scripts. Workload
invocations have a 120-second timeout, cancellation checks and process-group
cleanup. The agent can refuse an installed interpreter when its ownership
or path fails a trust check. Both modules publish `startup.cold`. Always
keep the module ID when comparing those measurements. On Linux the
startup observer polls a process descriptor when available, with a
250 µs polling fallback using `waitid`. Scheduling delays still affect
when the parent observes exit. PHP confirms a probe that would end
calibration with a second timing, adds a third on disagreement and keeps
the ordered probe trace.

Since PHP 2.0.2 and Node 4.0.1 the agent samples the direct interpreter's
resident memory while waiting, starting after 50 ms. It stops the process
group on a reading above 128 MiB for PHP or 256 MiB for Node and fails the
module. The same thresholds apply to readiness probes. The installed PHP
and V8 limits stay unchanged. An observation can add some work to a long
cold start. The agent never waits for a first observation after exit.

For a completed module, `context.resident_watch` records the threshold in
bytes, the interval in milliseconds and the counts of successful and
unavailable readings. A zero count can mean that processes exited quickly.
The totals exclude the separate readiness probe. Short spikes and other
processes can go unseen. Run on an isolated machine with spare memory.

### Databases, WordPress and deployment

The four fixed plans use a [local container runtime](../crates/darcbench-modules/src/container.rs)
with Docker on `/var/run/docker.sock` or local Podman. Plans with a
published loopback port require Docker 28 or later when using Docker.
Images must already be available by digest. The agent checks cgroup
enforcement with a disposable probe before benchmarking. Service
limits include 512 tasks and 1 GiB of memory, with swap disabled on
v2 or a combined 1 GiB memory and swap limit on v1. Inspect the actual
service evidence and the scope of each counter. A local client inside
the service contributes to its CPU time. Memory peaks can include
startup and preparation.

MariaDB, WordPress, Valkey and PostgreSQL each have a 90-second
readiness budget after launch and limit checks. Port connections,
in-container probes, inspections and pauses share the remaining time.
Each daemon probe gets at most five seconds. A late readiness reply
cannot start a measurement. Scheduling, process termination and resource
cleanup can add wall time. The deployment module times its own readiness
workload separately.

The agent creates disposable resources. No operator database is accepted
as a target. Check runtime permissions, image availability, memory,
daemon disk space and cleanup warnings. A local daemon can retain layers
and cache after a run.

The two database modules report one value per metric and one run of each
phase. The within-phase distribution of transactions in PostgreSQL covers
a different source of variation from repeating the entire phase. There is
no between-repetition CV for either module.

#### PostgreSQL

[`database.oltp` 2.1.0](../benchmarks/database/database.oltp.json)
uses pgbench and PostgreSQL in the same container with a scale factor of
10. Both select-only and read-write workloads have a 20-second throughput
phase with eight clients and a separate 20-second latency phase with four
clients sharing a target of 200 transactions per second. The schedule is
stochastic. A mean lag above 5 ms degrades the result. Report the backlog
and keep the measurements.

Latency starts at the scheduled instant. Use the **observed** p50, p95
and p99 to inspect the transaction distribution. Select one-based rank
`ceil(N × p / 100)` with at least 2, 20 and 100 observations, respectively.
The verifier checks the signed per-client sequences and reconciles their
count, mean, population standard deviation, average and maximum lag with
the independent pgbench summary. An incomplete phase loses all its latency
metrics. A warning identifies the failure and available rows remain in
the bundle.

The [pgbench 17 rate schedule](https://www.postgresql.org/docs/17/pgbench.html#PGBENCH-OPTION-RATE)
can put a transaction behind another transaction on the same client.
Subtract schedule lag from scheduled latency within each transaction.
The report computes a second distribution from those paired differences
and a third from the lags themselves. Use the same p95 rank and sample
floor in all three. These diagnostics do not change the metrics.
Total lag divided by total scheduled latency measures the share of
accumulated latency spent waiting to start. It is distinct from the
fraction of transactions delayed and from server utilisation.

At a sustained rate of `R` transactions per second, `C` serial clients
have at most `1000 × C / R` milliseconds on average per transaction
after dispatch. This necessary condition assumes continuously busy
clients. It cannot guarantee a delay-free schedule or identify a
bottleneck. The reported mean lag above 5 ms remains the only
saturation test for this workload.

An unsuccessful pgbench exit stops the sequence immediately. This also
applies if pgbench explicitly reports no space left on the device. A
zero failed-transaction count alone cannot distinguish a successful phase
from one that lost all clients. Setup and phase errors give the stage,
exit status when available and a fixed description for that space error.
Child output can contain database paths and is excluded from these messages.
An interrupted module may retain earlier confirmed summaries in
`pgbench_partial` for diagnosis. These carry no scored metrics, cannot
reconstruct a transaction log and do not authorise a later phase.

The scored **estimated** p95 still uses the printed mean plus 1.645 times
the printed standard deviation. See the
[paired logging study](experiments/2026-12-15-pgbench-tails.md) for errors
in both directions. Transaction logging adds work in version 2. Compare
like versions. The client competes for server CPU and the WAL lives on
tmpfs. Production durability and storage costs will differ. These are
pgbench results. No TPC score or tpmC claim follows from them.

#### Valkey

[`database.cache` 2.2.0](../benchmarks/database/database.cache.json)
runs 100,000 requests per command with 50 clients, a 10,000-key space
and 64-byte values. The four closed-loop rates cover GET, SET, INCR and
depth-16 pipelined GET. The agent records the image's `appendonly` and
`save` settings. Persistence activity can affect the service even on
its 512 MiB tmpfs. Inspect the five INFO snapshots bracketing the four
phases alongside the client timers. The verifier checks command deltas,
reads, misses and errors against each phase.

A separate five-second PING probe measures the unloaded round-trip mean
and maximum. Its individual samples have millisecond resolution. Zero
readings survive with a resolution warning. A zero cannot serve as a
scoring denominator. Latency under load remains unknown.

#### WordPress

[`wordpress.site` 2.0.1](../benchmarks/wordpress/wordpress.site.json)
generates a WordPress and MariaDB fixture with 300 posts, 12 pages
and 772 comments. The cold origin has one observation. The homepage and
archive each receive six priming requests, then six local warm-ups before
their series. The authenticated dashboard has six local warm-ups. Each
steady path needs at least five usable responses in nine timed attempts
(HTTP 200 and at least 20 KiB of body). Failed attempts remain visible.
The separate capacity phase uses 1–32 closed-loop workers. Only responses
completed within the ten-second window contribute to throughput. Failed
and unfinished attempts reduce the success fraction.

Inspect the fixture checksum, theme and OPcache. Page and object caches
are disabled. The earlier proposed cached variant would require a separate
experiment. WordPress blocks external HTTP at application level. The
private bridge supports port publication and supplies no egress firewall.

#### Container deployment

[`deployment.container` 3.1.0](../benchmarks/deployment/deployment.container.json)
times a build with `--no-cache` and a subsequent build with caching
permitted. The ratio divides the first time by the second and can be
below one. The first build warms the second. Neither the initial cache
state nor a cache hit is guaranteed. Local save and reimport rates use
the measured archive size. Removing a tag before reimport can leave
layers in place. Seven BusyBox starts include command execution, exit
and removal. Five HTTP readiness trials require the expected 404 from an
empty document root. The trace retains timings and failures. Real service
initialization adds application work.

## 5. Environmental controls

### Resource accounting

[Preflight](../crates/darcbench-agent/src/preflight.rs) evaluates the
resolved plan before any workload. A preview reserves nothing. Starting a
run repeats the checks. Review storage, RAM, network and duration estimates
even when the risk policy permits a run. A forced acknowledgment can clear
a warning on a production-risk machine. It cannot clear a blocker.

**Linux software RAID.** A consistency check can consume I/O bandwidth
even with little load per CPU. The [MD monitor](../crates/darcbench-inventory/src/storage/md.rs)
reads the [kernel's activity and redundancy counters](https://docs.kernel.org/admin-guide/md.html).
Checking, rebuilding or degraded arrays raise a production risk for
workloads, including CPU-only plans. Incomplete visibility raises a
warning. With `--require-all`, any of these conditions blocks the plan
even with `--force`. The scope is all visible MD arrays, since CPU, RAM
and I/O can be shared across filesystems.

For idle arrays with complete coverage, the agent checks again before the
first module and on each telemetry tick. A change of visible array names,
loss of coverage, maintenance or degradation requests cancellation. The
bundle records the stop reason. The monitor cannot see work between ticks,
arrays hidden by a namespace or a separate hardware controller. It does
not arm when there was no visible array at inventory time. If the operator
starts with an existing concern, the bundle discloses the missing guard.

A positive `mismatch_cnt` gets a separate diagnostic. The
[MD documentation on mismatches](https://man7.org/linux/man-pages/man4/md.4.html)
explains why the counter alone cannot establish data corruption on a mirror.
The stricter rules for identifying a comparable RAID1 storage target still
apply. The benchmark only reads the counters.

**Space and memory.** Check a 2 GiB reserve for state, for results
including retained evidence and for any required scratch. Unknown
space fails the corresponding check. The scratch budget combines
retained footprints with the larger of the storage fixture and transient
deployment scratch. A storage fixture must fit in one eighth of free
space. Container plans also check actual engine storage, scratch and
applicable image staging paths, adding costs on shared filesystems.
Concurrent consumers can still exhaust space after a check.

Memory planning includes the largest sequential workload, retained evidence
and memory-backed output where applicable. A share above 10% of effective
availability raises a warning and above 60% blocks. The memory module
also checks its minimum buffer requirement. Estimates cannot cover
every allocation by a service or its daemon.

**Logical writes.** The storage allowance per pass is

```text
S = 600 MiB/s × target seconds
limit = fixture bytes + 5 × S × (2 + warm-ups + measured repetitions)
```

The two extra allowances cover the ramp and all calibration probes
combined, one allowance each. The multiplier 5 is the sum of the shape
weights. Sequential write gets 2, random QD1 write 0.25, random QD16 write
1.5, mixed QD16 1 and write plus sync 0.25. The mixed limit treats every
operation as a possible write. The ramp runs up to 64 operations. Phase
caps are 2,048 sequential or 131,072 small operations, rounded to batches
of one or sixteen. A fast system can finish before the target.

| Storage schedule | S | Maximum per pass with a 2,048 MiB fixture |
|---|---:|---:|
| Quick or Endurance | 120 MiB | 6,848 MiB |
| Standard, including `standard-local` | 180 MiB | 11,948 MiB |
| Deep | 300 MiB | 26,048 MiB |

Endurance preflight budgets at least two passes, otherwise the target
seconds divided by estimated cycle seconds rounded down. The runner
reserves the **entire** storage allowance before each cycle. It returns
unused bytes only when a completed or degraded pass supplies the matching
`logical_write_limit_bytes` and positive `logical_write_bytes` within
that limit. A failed or inconsistent pass consumes the full reservation.
If another reservation cannot fit, the run stops and says so in
`stopped_because`. It completes when at least two cycles were measured,
since retention can then be computed, and otherwise fails. Both keep the
observations. Node.js has a separate write-volume estimate. Journaling,
compression, device write amplification and container storage can all
change the physical cost.

**Retained results.** Preflight includes evidence in the memory estimate
and checks the results filesystem for a 2 GiB reserve plus expected
output even for one pass. The [admission experiment](experiments/2026-12-15-endurance-memory.md)
tests the boundary at seven capacities. The profile's logical workload
write allowance excludes state, logs and report files.

For Endurance, a faster cycle can leave **less** headroom at the same
elapsed time. More completed cycles mean more retained measurements.
Treat the preflight peak as a plan. The [cycle
check](../crates/darcbench-agent/src/evidence_cost.rs) counts completed
passes and elapsed seconds separately, then budgets for one more pass.
It adds space for any excess event bytes already logged and tests the
projected peak against 60% of the initial available memory.

The live check uses current available memory. It charges new evidence
and the larger of the work buffers and the space to finish, including
expanding earlier calibration traces. These phases run sequentially.
It also checks the RAM module's 25% limit after allowing for evidence
growth, and checks inodes and free space for the results. A recording
can therefore end before the target even when the last RSS sample was
below the preflight estimate. Inspect the recorded stop reason before
making a shorter plan. A sampled RSS value alone cannot explain a stop.

**External traffic.** One network invocation shares a 512 MiB ceiling for
decrypted HTTP response bytes read by the application across preparation,
warm-ups, measurement and failures. Each read reserves bytes and returns
unused allowance. A reserve for opening reads reduces the planned bulk
payload. DNS, requests, TLS, transport overhead and unread buffered data
can increase metered traffic beyond that figure. Connection and individual
socket I/O timeouts are 10 seconds. System DNS and repeated socket calls
can make a whole request take longer.

### Runtime safeguards

Inspect scope, CPU affinity and quotas, the frequency governor, swap,
storage stack and pressure indicators where available. Preflight warns
above a one-minute load average of 0.70 per available worker. An already busy
machine and competing work that starts during the test require different
evidence. A single CPU frequency reading may come from the first allowed
CPU while workers execute elsewhere.

Execution scope is a local observation. Container evidence takes
precedence. An explicit virtual-machine product, a hypervisor CPU
flag or the kernel hypervisor type can identify a guest. A DMI
provider name alone leaves scope unknown. Keep the cloud hint
separate from the hypervisor identity. An unrecognised hypervisor
type cannot identify Xen. A bare-metal classification still relies
on negative evidence and a meaningful DMI identity. It provides no
hardware attestation. The [field protocol](FIELD-STUDY.md) requires
independent operator confirmation.

The [runner watchdog](../crates/darcbench-agent/src/runner.rs) samples
during one-shot and cycling runs. It checks the initial temperature before
queuing the first module, including the first observation in both thermal
guards. Later checks request cooperative cancellation.
A blocked I/O operation or cleanup can delay the actual stop.

| Guard | Condition and action |
|---|---|
| Runtime | Stop above twice the requested target, capped at 25 hours. The one-shot ceiling is two hours. |
| Paired CPU thermal limit | Block at preflight or request a stop on a single valid reading with minimum margin at or below zero. Preflight warns at positive headroom up to 5 °C. |
| Absolute temperature | Block at preflight at 100 °C or above. Stop during a run after 30 consecutive readings at or above 100 °C. A cooler or missing reading resets this count. |
| Development Intel core-only fallback | Require complete coverage. Block at 80 °C or within 10 °C of critical at start. Stop at 85 °C or within 5 °C of critical while running. Stop immediately at a channel cooling maximum, on a critical alarm or on lost coverage. |
| Residual CPU estimate | At least 10% of the whole machine for 20 consecutive valid observations degrades the module active at the threshold and on subsequent qualifying samples. At least 40% for 300 consecutive valid observations requests a stop. A missing CPU observation holds the counters. |

Pair each valid package or die reading with its own channel's critical
limit and take the smallest margin. The hottest reading can belong to
a different package. `cpu_critical_margin_partial` marks incomplete
coverage. Without a valid reading the agent cannot enforce a sensor
limit. See the [sensor tests](experiments/2026-12-15-thermal-sensors.md)
and the Linux [hwmon](https://docs.kernel.org/hwmon/sysfs-interface.html),
[coretemp](https://docs.kernel.org/hwmon/coretemp.html) and
[k10temp](https://docs.kernel.org/hwmon/k10temp.html) interfaces. AMD
Tctl and Tdie are distinct. A Tctl threshold cannot be borrowed for Tdie.
A device that exposes only Tctl supplies an absolute temperature without
a margin.

### Residual CPU

Compute two shares of visible processor capacity. The first uses
[machine counters](https://man7.org/linux/man-pages/man5/proc_stat.5.html).
The second uses elapsed monotonic time between the midpoints of process
reads, the online CPU count in those machine readings and the system
[clock tick rate](https://man7.org/linux/man-pages/man3/sysconf.3.html).

```text
busy     = busy_ticks / total_ticks
agent    = process_ticks / (ticks_per_second × elapsed_seconds × online_cpus)
residual = 100 × max(0, busy − agent)
```

Linux documents [limitations of timer accounting](https://docs.kernel.org/admin-guide/cpu-load.html).
Even with the same USER_HZ units, process times can be
[adjusted to scheduler runtime](https://github.com/torvalds/linux/blob/v6.8/kernel/sched/cputime.c#L501-L529)
while the aggregate accumulates fewer ticks than elapsed capacity. Using
the observed machine total for both shares then overstates the agent's
share. A change in online count invalidates the process interval. Hardware
hotplug between the two reads can escape detection. These percentages
estimate occupancy and cannot measure work per second.

Linux [process counters](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html)
include child CPU in fields 16 and 17 after a consuming wait. This can
move an entire invocation into a later interval. Since PHP 2.0.1 and Node
3.0.1 the total also includes the live interpreter. The sampler checks the
PID and its parent and retries one concurrent transition. The supervisor signals
the handover before reaping. It never waits for telemetry. PIDs stay local.

An unreadable interpreter or unresolved handover makes that endpoint
unavailable for residual CPU. Neither adjacent interval can reset or
advance the guard. A decreasing process total also invalidates its delta.
Machine busy time remains separate. Check guard disclosures for incomplete live
accounting. Tick granularity, separate reads, kernel work, other children
and the short spawn interval can still affect attribution. A residual
alone cannot identify a noisy neighbour. The
[interpreter controls](experiments/2026-12-15-interpreter-cpu.md)
show both the missed load with a common denominator and the residual
noise after changing the calculation.

The load guard is disabled for detected
containers or when affinity or a cgroup quota covers fewer CPUs than
`/proc/stat`. Container workloads suspend this guard. Entering or leaving
a suspension resets both counts. A delta overlapping a suspension remains
in telemetry and cannot count toward either threshold. This applies even
to a whole workload between ticks and to intervals spanning a missed read.
The tally can span eligible modules. A read crossing between attempts
retains its run-wide effect. It has no module attribution, even when the
same module begins another cycle. A warning attaches to the next stable
attempt only if its own observation still meets the threshold. A stop
remains immediate. The peak covers all observed intervals, including suspensions.
Check the guard disclosures, load warnings and stop reason. Thermal and runtime
checks remain active.

The live-host screen reads TCP listener port numbers in the current
network namespace. The Linux [TCP table](https://docs.kernel.org/networking/proc_net_tcp.html)
has distinct [IPv4](https://github.com/torvalds/linux/blob/v6.8/net/ipv4/tcp_ipv4.c#L2758)
and [IPv6](https://github.com/torvalds/linux/blob/v6.8/net/ipv6/tcp_ipv6.c#L2127)
headers. A recognized header with no data rows is a valid empty table.
The reader validates the slot, endpoint widths and state, keeps valid
listener ports and records incomplete coverage if it cannot interpret
another row. It treats an absent IPv6 table as optional only when the
IPv6 interface listing is also absent. A missing or unreadable IPv4 table
always leaves a gap. This probe cannot see services in other namespaces.
The same warning threshold applies to active production signals and
incomplete listener coverage before a workload places load on the host.

The preflight load warning and production risk thresholds divide the
one-minute system load by the available worker count. This conservative
screen can include work outside a limited allocation and tasks waiting
for I/O. It does not measure CPU utilisation. If a visible quota is
already tighter than affinity or the worker count and counter coverage
is unknown, the runtime load ceiling stays unavailable. Otherwise,
unresolved scope, quota, affinity or counter coverage produces a warning
and the ceiling remains active on valid intervals. Endurance additionally
requires observable affinity and quota throughout the run.

The [guard experiments](experiments/2026-12-15-run-guards.md) exercise
a shrinking cgroup, a critical initial reading, CPU intervals across
suspension and concurrent cancellation polling.

### Signed workload comparability evidence

The [module specification](BENCHMARK-MODULE-SPEC.md#compatibility)
defines the signed major version and declared facts held in
`ModuleResult.context["darcbench.comparability"]`. The agent derives the
facts from module context, metadata and redacted inventory. Missing
historical evidence stays missing.

### Comparability rules

[Local comparison](../crates/darcbench-agent/src/index.rs) rereads both
saved bundles and refuses a bad signature. A failed independent check,
degraded or incomplete module, interrupted run, non-release build or
Custom result prevents a comparable verdict. It checks agent version,
target, signed executable SHA-256, scoring model and calibration status, profiles,
cycle duration, scheduled modules, metric coverage, units, directions,
category contributors, workload majors and signed fingerprints. The
independent variance limit, required metadata and required contributions
within the profile also apply. Quick can legitimately omit Network and Web.
This omission alone does not prevent local comparison of two Quick runs.

The dashboard and CLI default to `same-host`. A differing performance
inventory digest blocks that comparison. CLI `compare --scope cross-host`
permits that difference alone and prints both inventory digests. A missing
or malformed executable hash leaves identity unknown. Different hashes
conflict even when both builds report the same version. Check published
artifact provenance separately. Matching inventories cannot identify an
individual machine.

Code placement can affect timing even for an unchanged kernel. Static
packages [align adjacent project objects](ARCHITECTURE.md) to reduce
one source of variation. This does not stabilize offsets within an
object, guarantee the same generated instructions or control scheduling.
When evaluating a layout change, hold the toolchain, target and workload
fixed. Verify the emitted code, alternate the order of complete runs,
repeat each executable and compare the differences with same-build
repeats. Record every run, including unstable or interrupted attempts.
Keep each executable digest separate when establishing reference rates.

A known conflict is `incomparable`. Without a known conflict, insufficient
verified evidence can leave the status `unknown`. Matching on the available
facts cannot guarantee identical CPU placement, local contention, CDN
routing or service state. A ratio can remain visible for investigation
even when the runs fail the comparison checks.

The Web contract matches the measured fraction of small-object capacity.
The local comparator also requires identical verified absolute offers
before presenting a directional change for either Web latency metric.
It shows both rates and the range of successes per measured window. Missing
offered rates preclude that claim. Comparisons of capacity and the original
aggregate remain about the relative workload. See the
[API](API.md#get-apiv1runsbaselinecomparecandidate) for the per-row flag.

Cycling runs are always labelled incomparable by this direct comparison.
Metric rows come from cycle zero while scores can describe the last complete
cycle. Use the cycle timeline and retention windows to study sustained
performance.

## 6. Invalidation rules

The [validator](../crates/darcbench-report/src/validate.rs) applies
`dbv/0.5.0`. For a saved result, offline verification checks the signature,
[metric evidence](../crates/darcbench-report/src/evidence.rs) and score
card against the original model. The local verdict produced during a run
has a different scope. It cannot replace verification of the saved file.

| Verdict | Conditions in precedence order |
|---|---|
| `Invalid` | Incomplete run, cancelled module, reversed timestamps, incompatible schema or protocol, inconsistent measurement evidence, or a strict check finding a bad signature, unknown model or score mismatch. |
| `Custom` | An otherwise nonfatal run has the Custom or ReadOnly profile. Preserve any additional reasons. |
| `Partial` | A required category is absent, a module failed, was skipped or degraded, applicable measurements are unstable, required metadata is missing or the build is outside release mode. |
| `SelfReported` | Highest status available after successful local verification. Provisional scores carry no ranking authority. |

The validator applies its own 0.25 instability bound to eligible central
metrics in addition to module-specific warnings. It exempts dispersion
metrics, tail quantiles and diagnostic network phases without an anchor
in the source model. A generator saturation warning can degrade a result.
An individual module failure can leave a partial result when other work
succeeds. A failed run is invalid even when it contains usable observations.

## 7. Signatures and evidence

An Ed25519 signature authenticates the canonical signed content against
its key. The operator controls the host and can control the key and agent.
A signature cannot establish a genuine hardware configuration or an honest
measurement. The bundle includes a digest of the event prefix available
before signing. Checking individual events requires that log. A summary
cannot recreate missing request timings, network packets or CPU counters.

Keep original signed bundles when rescoring. A new model can answer a
different scoring question without changing the source measurements,
verdict history or workload version. The [verification design](adr/0008-result-verification.md)
describes stronger evidence for higher tiers. The local candidate makes
no remote attestation claim.

## 8. Reproducibility targets

The table preserves the earlier **proposed** CV targets for repeated runs
on an idle dedicated machine. Its historical warning and rejection columns
are research goals. The RC applies the within-run rules in sections 2 and 6.

| Workload family | Target CV | Historical warning above | Historical rejection above |
|---|---:|---:|---:|
| CPU | < 0.03 | 0.15 | 0.25 |
| Memory | < 0.05 | 0.15 | 0.25 |
| Storage | < 0.10 | 0.20 | 0.35 |
| Network | < 0.15 | 0.30 | 0.50 |
| Web | < 0.08 | 0.20 | 0.30 |

For an empirical comparison report the workload and build versions,
machine and execution scope, repetition plan, coverage, failures, raw units
and variation across independent runs. The [archived August bundles](../corpus/2026-08/)
and [field observations](FIELD-EVIDENCE.md) provide historical evidence.
The new major versions still require independent calibration and wider
testing before population-wide thresholds can be justified.
