# How to read a report

A guide to `report.html` for somebody who has to decide something about a
server and has not read the methodology. Work from top to bottom. Most
mistakes come from starting with the largest number on the page.

## Review the full report

Open `report.html` locally. On a narrow screen, move sideways inside a
wide table to see its remaining columns. The first column stays in view.
With a keyboard, Tab to the table and use the left and right arrow keys.

For more than 12 cycles with recorded attempts, the HTML groups the
measurements by cycle. The last group starts open. Expand an earlier
range to see every module, warning and measurement for those cycles.
In **Performance dips by cycle**, the cycle at the low point links to
its measurements in the same file. Identical memory plans in consecutive
cycles share a row. The range ends at a change or missing cycle.

Expand the sections you need before printing. Check the page count for
long cycling runs. The full report includes individual measurements and
environment details. For a short handout, use the
[printable score sheet](#print-a-score-sheet).

## Terminal check

To review a local run over SSH, use the same state directory as the agent.

```bash
darcbench report --summary
darcbench report "$RUN_ID" --summary
darcbench report "$RUN_ID" --score
darcbench report "$RUN_ID" --score --json
darcbench report "$RUN_ID" --timeline
darcbench report "$RUN_ID" --timeline --json
```

With no ID the agent selects the latest signed completed run, by recorded
finish time. It warns about unreadable or unverified runs it skips. Supply
an ID to check exactly that run, including a cancellation. Both files must
be available in the local run directory. To check two exported files, use
`verify` with `--events`.

The summary checks the signature, measurement evidence, score card and log
before showing results. An unreadable file or malformed bundle returns 1.
Conflicting formats return 2. A failed integrity check returns 3 with no
summary. A consistent recording of an invalid run also returns 3 and shows
the local verdict with the scores withheld. Exit 0 can include a Partial
or Custom result. Neither is eligible for ranking.

### Why a score can disappear

The agent can finish calculating a score before a cancellation, a failed
save or the final validity decision. The dashboard removes those figures
on an interrupted or invalid outcome. History, comparisons and newly
generated HTML withhold them too. For older HTML, regenerate the report
from the signed bundle. The original files stay unchanged.

A signed JSON bundle or event log can therefore contain a numeric total
even when no score should be used. Check the lifecycle state, recorded
verdict and independent verification. Measurements from completed work
can still help diagnose an interruption.

### Follow a score

In the dashboard, open a saved recording and choose **Explain score**.
Expand a category to see exact measurement names and select one to read
its repetitions. The agent rechecks the saved files each time you open
the explanation. A change to the recording requires reopening it.

`report --score` starts with the same checks. An interrupted or invalid
recording produces no score output and exits 3. Use `--summary` for the
diagnosis. A completed, reproducible run can still have no Total. In
`dbs/0.3.0-dev`, a network-only run has a diagnostic category and no
contributing categories.

Read the **Geometric mean**, then **After stability**, then **Total**.
The first change comes from the stability multiplier. The second applies
only when the weakest participating category limits the result. A default
factor means there was no eligible series with a measured coefficient of
variation (CV). The same factor can arise from a measured median CV of 10%.

Each row shows a ratio against a provisional reference. Twice the throughput
and half the latency both give a ratio of 2. **Group** is the weight within
the category. **Mean** is the weight among all contributors to the first
number. These are geometric weights. Adding or removing a metric can change
the other weights. For example, doubling a ratio with a 10% mean weight
multiplies the mean by `2^0.10`, about 1.072, if everything else stays fixed.

The final section explains the separate application scores. A degraded
module can inform a category while leaving an application score unavailable.
Use `--json` to see the recorded value, reference, direction, unrounded
weights and all required sources. For the underlying repetitions, copy the
metric name and cycle into `report "$RUN_ID" --samples MODULE/METRIC --cycle N`.
The [scoring rules](SCORING-SYSTEM.md) explain independent verification.

### Print a score sheet

Open **Explain score** and select **Printable score sheet**. From a
terminal, [save the same HTML](OPERATIONS.md) with `report RUN_ID --sheet`.
Open the file offline and use the browser's Print command. Select A4 or
US Letter in portrait and turn off browser headers and footers. Check the
preview before saving to PDF. A browser can add the file path or URL.

Check the verdict, workload and number of standard categories first.
An unavailable total or application score means there was insufficient
evidence. The digest at the bottom identifies the source recording.
Someone can edit a printout, so keep the original signed bundle and
events to reproduce it. Use `--score --json` for unrounded numbers and
`--summary` to investigate warnings.

### Check the measurements and conditions

**Interrupted attempts** lists observations made before a failure
or cancellation separately. A PostgreSQL read can finish before
a write fails. Its transaction count and rate can help explain the
attempt, but there is no score for the interrupted module. A reported
space error does not identify a physical disk. The database uses a
private memory-backed filesystem. Look for a recorded exit code and
the affected phase before investigating the service.

Cache windows, deployment attempts and HTTP response bytes describe
work recorded so far. A count of attempts does not imply success.
A missing observation leaves the amount of work unknown. The terminal
summary shows up to eight attempts. The HTML report, recording view
and `report --diagnostics` include every recognised interruption.

**Interrupted samples** appears in a saved dashboard recording and in
`report RUN_ID --summary` when a recognised attempt stopped after
emitting samples. For example, a memory limit can fall between two
operations. A run with zero completed metrics may still have emitted
four warmups and twenty measured events. The last sequence number
points to the corresponding line in `events.ndjson` (add one for a
text editor). The repetition index starts at zero for each metric
and includes warmups. A zero value can indicate a failed invocation.

Use `darcbench verify bundle.json --events events.ndjson --json` for
the full list. The summary displays up to eight streams. A missing row
does not establish that the agent did no work. The bundle by itself
cannot establish this history. An interrupted run remains invalid even
when every recorded observation can be checked. See the
[resource limit tests](experiments/2026-12-30-cgroup-limits.md).

**Check PostgreSQL dispatch delay.** Compare the read-only and read/write
phases separately. A scheduled latency of 50 ms with 35 ms of lag means
that the transaction waited 35 ms to start and took another 15 ms to
finish. The latter includes client work. A high lag share can mean that
earlier transactions kept the clients busy.

The four clients share an offered rate of 200 transactions per second.
That allows an average of 20 ms per transaction after dispatch, even if
all four clients stay busy. A workload averaging 25 ms would need five
busy clients to sustain that rate at the same latency. A lower mean
can still hide bursts and uneven delays. The warning uses a different
quantity, the mean lag reported by pgbench. It triggers above 5 ms.

Read each observed p95 on its own. The slowest starts and the slowest
finishes can be different transactions. Subtracting two percentiles
cannot recover the third. The report leaves p95 blank below 20
transactions. It preserves the original scheduled latency and score.

**Check what actually ran.** A Custom run can use the Endurance schedule.
The time target helps the agent decide whether to start another whole
cycle. For example, a three-minute request that records 168 seconds is
12 seconds below target. That gap alone cannot tell you whether the
run was interrupted. Check the final state, any stop notice and the
number of completed cycles. A storage write budget can end a run early
with a completed state.

**Review guard limitations.** A smaller CPU set can leave the external
load ceiling unavailable. Activity elsewhere on the machine is then
hard to attribute. Treat these results cautiously, especially on shared
servers. The terminal and saved dashboard show known categories. The
HTML report includes each recorded message. A missing message does
not establish that every check ran.

**Read the coverage first.** Sample counts include repeated measurements
in different cycles. Agent RSS is a sampled peak and can miss brief peaks
between ticks or at finalisation. A missing critical margin is unknown.
The spread check only counts eligible series. A flag warrants a closer
look at the measurements. For cycling runs, the two spread lines separate
changes between cycles from changes within each cycle. Web CPU time per
successful response includes both ends of the local connection. Use
`report "$RUN_ID" --diagnostics` for the underlying breakdown.

**Find an unstable series.** Read **Variation by category** in the
dashboard or HTML report, or **Series CV** in the terminal. The median
column uses the cycle chosen by the scoring model. A count of 9/10
means nine of the ten recorded metrics with a reference had a coefficient
of variation. An unavailable CV contributes no observation. Zero means
the reported spread was zero. The current model excludes Network from
stability. Older models included it.

The peak is the highest CV within a single series anywhere in the
recording. A row can show a steady median in cycle 7 and a 30% peak in
cycle 2. Check cycle 2 for a transient problem. In a saved recording,
select the peak metric to see that series directly. In the terminal,
`c2` means `--cycle 2`. Some workloads retained only a summary. The
peak can come from a degraded module or a partial cycle. A longer
recording gives more opportunities for an extreme value. Inspect
coverage, settings and sample counts before comparing peaks.

**Check for drops followed by recovery.** With nine or more complete cycles,
look for **Performance dips by cycle** or **Cycle dips** in the terminal.
For example, if the first three cycle medians are 100, 101 and 99 then
the baseline is 100. Later throughput of 94, 93, 95, 100, 100 and 100
produces two dips out of six. The lowest point is 93% in cycle 4.
The final three values still give 100% retention. Select cycle 4 to
open its repetitions, or use `--samples MODULE/METRIC --cycle 4`.
The [comparison](BENCHMARK-METHODOLOGY.md#performance-dips-by-cycle)
accounts for metric direction. It excludes partial cycles. The terminal
lists up to three affected series, ordered by how often they dipped.
Use `--diagnostics` for every checked series.

For each metric, **Any rep below** and **All reps below** count cycles.
With the same baseline of 100, repetitions of 90, 91, 94, 95 and 98
give a low median of 94. Two repetitions reached the threshold, so
this cycle contributes to **Any rep below** and leaves **All reps below**
unchanged. All five values would have to fall below 95 to count there.
Warm-ups are excluded. A single low repetition cannot establish a cause.

**Locate a change in a long run.** Use `--timeline` with the same files
and exit statuses as `--summary`. Each row starts at the indicated number
of seconds after the run began. The three CPU columns show peak busy,
residual and stolen time as percentages of host capacity. Residual CPU
can include work anywhere on the machine. The table shows the lowest
frequency and critical temperature margin, highest temperature and peak
agent RSS in each window. These extremes can occur on different ticks.
An asterisk marks incomplete coverage. A dash means there was no
reading. Zero is a measurement. Check the tick count and the longest
interval between ticks before drawing conclusions about a quiet period.

In a saved recording, choose a signal under **Whole recording timeline**.
Jump to the first minimum or maximum, then inspect nearby windows.
The pointer under the plot indicates the selected window. For a small
percentage signal, **Fit scale to peak** sets the upper limit to its peak
and keeps zero as the lower limit. Switching signals resets the scale.
The recent telemetry chart below it still shows individual ticks.

For a closer look at background activity, choose **Residual CPU**, enter
a percentage and select **Find peaks**. For example, a threshold of 4
finds the same readings as
`darcbench report "$RUN_ID" --timeline --external-above 4`.
Each group starts with a reading strictly above the threshold. A missing
reading or one at or below the threshold ends it.
A dashed line marks a threshold inside the plotted range.
The dashboard jumps to the first group's peak. Use **Next peak** or the
group selector to move between windows. A group can cross a window
boundary.

**Highest peak** jumps to the first occurrence of the highest reading
in the whole recording. The list keeps the first 256 groups. If the
highest reading first appears later, the dashboard also shows that
group with its original number. Choose **First peak** to return.
The terminal identifies this later maximum above the table. Counts
always include all groups. A gap has no measurements, and even a
precise time match cannot identify a particular process.

CPU percentages describe counter deltas that can span several intervals.
A temperature dip and a throughput change in one window do not establish
a cause. The [JSON view](DATA-MODEL.md#recording-timeline) gives counts,
unrounded ranges and the cycles containing observations where available.

**Check how the agent's memory changes.** Select **Agent RSS** on the
timeline or run `report --timeline`. On complete runs with enough
observations the comparison shows the median of the minimum sampled
RSS per cycle in the first and last thirds. Every cycle gets one vote
regardless of duration. Look at the range of readings per cycle. Sparse
sampling can miss minima as well as peaks.

RSS covers the agent process. Child processes are excluded. Evidence
kept for the report and pages retained for reuse by the allocator can
both raise the minimum. A rising series alone cannot establish a leak.
The comparison uses [signed cycle boundaries](DATA-MODEL.md#recording-timeline).
To see individual observations per cycle, inspect
`event_log.agent_rss_by_cycle` from `verify --events events.ndjson --json bundle.json`.

**Compare the cache probe with the L2 share.** In **Memory working sets**,
a 512 KiB probe and a 512 KiB share leave no space for other data under
that sharing assumption. Equality alone raises no warning. The recording
cannot tell which reads hit L2. The share can be unknown even when the
buffer size is known. The terminal and saved dashboard give one plan when
all measured cycles agree. For changes between cycles use the HTML report
or `report --diagnostics`. Each size covers one stream. A triad at 32 MiB
per stream uses 96 MiB across its three buffers.

**Read CPU speedup per task.** A speedup of 3× with eight workers means
three times the measured throughput of one worker, or 37.5% scaling
efficiency. It cannot tell you how busy the CPUs were or which worker
count would be fastest. The terminal shows the two ends of the range
across tasks. The saved recording and HTML show each task separately.
The observed range covers the recorded cycles. The last column asks
how much one changed reading in each series could move the estimate.
If those bounds cross 1×, that change alone could reverse or erase
the measured advantage. The bounds have no confidence level.

Compare the **affinity** line too. For example, an allowance of eight
logical CPUs on four reported cores includes siblings that share cores.
The number of workers can be lower when a CPU quota applies. Check
`doctor --json` for `affinity_topology` (null if unknown) and the quota.
If any CPU cycle is degraded, inspect its warnings. A failed CPU
validation check suppresses the speedup comparison.

## 1. Can the report be trusted?

Go to **Local verification** first. The state is one of these.

| State | What it means for you |
|---|---|
| `SelfReported` | Complete, signed and consistent. The best result a local check can give. |
| `Partial` | The run ended, but part of what the profile requires is missing or unsteady. The listed reasons say which part. The rest can still be read. |
| `Custom` | Somebody chose the workloads or the duration. Fine for investigating, meaningless next to a standard total. |
| `Invalid` | Interrupted, stopped by a guard, edited or damaged. Do not base a decision on it. |

A valid signature proves that the file has not changed since a particular
agent signed it. It does not prove who ran that agent, or that the machine
was idle.

If a colleague sent you the file, check it yourself.

```bash
darcbench verify bundle.json --events events.ndjson
```

## 2. Was the machine in a normal state?

Read every banner before the numbers. Three matter most.

- **This run was stopped early** gives the reason. A run stopped for its
  temperature or its time limit describes a problem, not a capacity.
- **Not every guard could run here** lists protections that were off. Inside
  a container the agent cannot see what the rest of the host is doing.
- **Workload settings changed between cycles** means that the figures mix
  different configurations. They cannot show how performance held up.

Then look at the CPU temperature, the steal time and the other load. Steal
time is the share of time a virtual machine waited while its host served
somebody else. If it is high, the result describes the neighbours as well.

## 3. What did it measure?

Prefer the metrics table over the scores. Each row has a physical unit, such
as milliseconds or MB/s. Inspect the count and the method. A repeated
measurement usually reports a median. Some service phases have one
observation or an estimate derived from a summary.

- **Direction.** Lower is better for times, higher for rates.
- **CV** measures spread relative to the mean. Where the verifier applies
  the 25% threshold, a larger CV triggers a second check of the relative
  median absolute deviation or, for older records, the confidence interval.
  If neither exists, high CV alone suffices. Tails and dispersion metrics
  have separate treatment.
- **p99** estimates the 99th percentile. Its resolution depends on sample
  count, timer and estimator. Check how many observations support it.
- **Storage calibration** explains the count chosen before warm-up in
  version 4. Expand it in the HTML report or inspect
  `diagnostics.cycles[].storage_calibration`. Compare the last three probe
  times and the projected and used counts. A QD1 decision of `tail_floor`
  means 100 requests actually ran in each repetition. With `slow_tail`
  the device would have needed more than four target windows at the
  observed rate, so the report omits p99. [See the sizing rules](experiments/2026-12-30-storage-calibration.md).
- **Write plus sync** includes the 4 KiB write, data-only sync and
  repetition overhead. Ordinary random write p99 does not include a sync
  per write. Durability through power loss needs separate verification.

## 4. What is the score for?

A score of 1000 in a category means that the weighted result equals the
reference values. **Those values are provisional.** Every score is marked
`uncalibrated` until the reference hardware has been measured, so use it to
find the weak part of one machine and not to rank machines.

- The categories say more than the total. A weak contributing category limits the total to four
  times its own value, and the report says when that happened.
- The total does not include price. It is no estimate of how much faster your
  application will run.

## 5. Is server A better than server B?

Let the tool answer whether the question is fair.

```bash
darcbench compare <baseline> <candidate>
darcbench compare --scope cross-host <baseline> <candidate>
```

The default `same-host` check requires matching performance inventories.
It cannot prove physical identity. The explicit `cross-host` mode allows
different inventories and reports both digests. Both modes require the
same executable hash, comparable workload settings and adequate evidence.
A signed hash identifies the reported build. Verify its provenance separately.

Before a series, verify the package and set `AGENT_SHA256` to the trusted
digest of its executable. The archive has a different digest. To detect
accidental upgrades between preview and execution, use the same digest twice.

```bash
darcbench doctor --profile quick --expect-agent-sha256 "$AGENT_SHA256"
# Review the plan on the dedicated test host before applying load.
darcbench run --profile quick --expect-agent-sha256 "$AGENT_SHA256"
```

The option accepts 64 lowercase hexadecimal digits with an optional
`sha256:` prefix. Both commands stop before planning when the running image
cannot be read or differs, even with `--force`. A matching digest cannot
establish trust in a file you have already executed.

`doctor --json` reports `agent_build_hash`, `build_target` and `build_profile`.
`verify --json` reports the producing agent's digest from the signed bundle.
It returns `null` for an invalid signature, a malformed claim or missing data.
The same field in each side of `compare` lets you locate a changed build.
Expand **Agent SHA-256** in the dashboard to copy the full value.

`comparable` means that both runs did the same work under known conditions.
`incomparable` and `unknown` come with reasons, and no difference should be
drawn from them. Even for a comparable pair, run each machine at least twice,
at different times of day. A difference between two servers means little if it
is no larger than the difference between two runs of the same server.

### Compare copied recordings

Copy just `bundle.json` and `events.ndjson` from each finished run into
separate private directories on one review machine. Keep agent keys on
their original machines. Preserve the originals and check each file's
transfer checksum. The copies may still identify a host. Work on an idle
machine with enough memory for the larger recording.

```bash
# Keep the inventory check for repeated runs on one machine.
darcbench compare --recordings ./before ./after

# Only allow different inventories when comparing across machines.
darcbench compare --recordings --scope cross-host ./server-a ./server-b --json
```

Each argument names a directory. The first is the baseline. Names are
arbitrary and the signed run IDs must differ. The command checks both
signatures, reads both event streams through the final notification and
uses the same comparison rules as the local history. It reports each
bundle digest and event count. A missing log, mismatch or unreadable input
stops the command with exit 1 and no comparison on standard output.

Exit 0 means that a comparison was produced. Check `comparability_status`
and each metric's `change_available` before interpreting a ratio. Only
cycle zero contributes metric pairs. A verified recording of a failed
run can explain why a comparison is unavailable. For a separate check of
every cycle use `verify --events events.ndjson --require-complete bundle.json`
in each directory. Verify signer identity and executable provenance separately.

Two completed Quick recordings can have comparable measurements even when
the global verdict is Partial because Quick omits Web and Network. Conversely,
a Custom run has no standard comparison contract. On a cycling plan, metric
pairs describe the opening cycle while totals describe the last complete
cycle. These restrictions also apply with `--scope cross-host`.

To see how much measurements move within one CPU or RAM recording, use the
[cycle window study](experiments/2027-01-02-cycle-windows.md). It checks
the signed bundle and event log and reports counts for several window sizes.
A change between adjacent windows does not predict repeatability after
restarting the benchmark.

## 6. Will it last?

Use `endurance` to observe the test window. **Window retention** is the part of the
opening performance left at the end. Values close to 100% are good. A lower
value has several possible causes, including heat, exhausted burst credits and
a busy neighbour. Treat telemetry as clues. Check provider and host records
before attributing a cause.

## Common mistakes

| Tempting conclusion | Why it does not follow |
|---|---|
| "The total is higher, so buy that one" | It is uncalibrated, and your application may depend on a single category. |
| "The network is slow" | The route to the test endpoints was slow at that time. Repeat it, and test from where your users are. |
| "The web server handles this many visitors" | `web.static` runs the client and the server on the same machine and leaves out your application. |
| "One bad repetition is an error, ignore it" | Outliers are flagged and kept on purpose. A machine that is sometimes slow is sometimes slow for your users. |

The complete definitions are in the [methodology](BENCHMARK-METHODOLOGY.md)
and the [scoring system](SCORING-SYSTEM.md). Before sharing a report, read
what it reveals about the machine in [privacy](PRIVACY.md).
