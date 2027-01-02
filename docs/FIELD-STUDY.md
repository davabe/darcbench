# CPU and memory field study

This is the offline field protocol for 0.3.0-rc.3 with `cpu.mixed@4.0.0`
and `memory.bandwidth@4.0.0`. Use one copy of the
tested Linux package on **at least five distinct dedicated physical hosts**.
A coordinator assigns one alias per chassis and keeps that mapping private.
Different CPUs, memory topologies and architectures are useful here. Count a
dual-boot machine once. Do not count a VM, WSL, container or native Windows.
An `unknown` inventory requires independent physical confirmation by the
operator and keeps its original label in the report. A DMI provider
name alone can produce this result. Confirm the physical allocation
against the hardware or provisioning record before using `--collect`.
An unknown classification alone cannot qualify a host.

The question is whether extending noisy series improves **between-run**
repeatability of individual CPU and RAM metrics on each host. These Custom
runs use Standard workload parameters. They cannot establish a Standard
total, calibrate the scoring model or qualify a public result. For official
reference qualification see `docs/CALIBRATION-RUNBOOK.md` in the same source
revision. The model remains `dbs/0.3.0-dev` and uncalibrated.

The separate `check-reference.py` tool in the package screens a redacted
inspection for the much narrower DARC-REF-1 campaign. A dedicated physical
host outside that specification can still contribute to this field study.

To review one existing Custom Endurance recording, run
`python3 -IB study-cycle-windows.py --help` inside the extracted package.
Keep all the Python files together. See `CYCLE-WINDOWS.md` in the
package for the inputs, verification steps and limits. This check
uses consecutive cycles within one recording. The five separate
attempts below answer a different question.

## Candidate boundaries

0.3.0-rc.1 requires package, die or CPU thermal-zone telemetry. 0.3.0-rc.2
adds an experimental Intel core-only path and reads AMD processors that
expose only a control temperature. RC3 changes the scoring model. Start a
new series with the new build and its matching helper. Never combine
observations across these acquisition methods. An existing production
refusal remains final for that attempt.

Earlier RC3 builds used CPU 1.x, 2.0.0 or 3.0.0. CPU 4.0.0 writes the
same typed document and decodes all 64 records with bounded storage on
each worker's stack. This changes the work measured by both JSON
metrics. Start five fresh runs on each host, even when the agent version
and metric names match an earlier series.

## Before starting

- Use a maintenance window on an authorised, idle machine with no live
  services. Check background jobs, competing users and cooling locally.
  Run as a regular user. Keep governors, firmware, limits, security settings
  and cooling controls intact. Close the session without running if in doubt.
- Reserve up to 3 hours 30 minutes, including five runs of at most 15 minutes
  and four 30-minute rests, plus time for inspection and cleanup. Allow the
  host to reach idle temperature before the first measurement. Remain
  available to stop the study with Ctrl-C. A terminal disconnect can end it.
- Use Linux x86-64 or AArch64, Python 3.11 or later, readable CPU temperature
  sensors, unrestricted CPU visibility, observable L2 and last-level cache
  sharing and at least 3 GiB free in a private local directory. Record
  cooling or sensor limitations. Preserve gaps.
- Obtain the `candidate-<full-commit>` artifact from the successful **main**
  CI run on `davabe/darcbench` or an authenticated offline copy. Use the
  supplied full commit, tarball SHA-256 and agent SHA-256 from the reviewed
  handoff. Checksums inside an untrusted download alone cannot establish its
  origin. Stop on mismatch. Avoid downloading during measurement.

## Verify, preview and collect

Use a fresh private directory containing the candidate files. All parent
directories must exist and the path must be free of symbolic links. The
helper normalises the paths to the sibling directories below before it
passes an absolute state path to the agent. Set `COMMIT`,
`ARCHIVE_SHA256`, `AGENT_SHA256` (plain lowercase hex) and `LABEL` (such
as H01). The commit is an operator-supplied provenance label. The instrument
checks the executable digest before each attempt. The following Bash
commands assume a complete artifact and a trusted handoff for this target.

```bash
set -euo pipefail
umask 077
case "$(uname -sm)" in
  'Linux x86_64'|'Linux aarch64') ;;
  *) exit 2 ;;
esac
name="darcbench-v0.3.0-rc.3-$(uname -m)-unknown-linux-musl"
printf '%s  %s\n' "$ARCHIVE_SHA256" "$name.tar.gz" | sha256sum --check --strict
sha256sum --check --strict SHA256SUMS
mkdir -m 700 study
tar --no-same-owner -xzf "$name.tar.gz" -C study
cd "study/$name"
printf '%s  darcbench\n' "$AGENT_SHA256" | sha256sum --check --strict
opts=(--commit "$COMMIT" --sha256 "$AGENT_SHA256" --label "$LABEL")
python3 -I field-study.py "${opts[@]}" --output ../preview
```

Before each attempt, the helper checks that `module_versions` in
`doctor --json` lists exactly `cpu.mixed@4.0.0` and
`memory.bandwidth@4.0.0`. A missing or mismatched version stops collection
before any workload starts. The helper checks the signed plan and module
results again after verification. The `darcbench.field/2` report records
versions for the plan and each verified run. Retain the matching executable
hash and helper.

Investigate a suspected build effect in a separate
[four-run CPU experiment](experiments/2026-12-30-build-sensitivity.md).
Keep the field series on a single verified executable.

Review `../preview/attempt-01/{inspect,doctor}.json`, the terminal warnings
and the readiness conditions. Confirm the exact module list, zero workload
writes, zero network estimate and no unexpected services. Leave all refusals
in place. After the operator has confirmed a dedicated idle physical system,
run from the same shell and directory.

```bash
python3 -I field-study.py "${opts[@]}" --collect --output ../measurements
```

The helper invokes `inspect`, `doctor` and, only with `--collect`, `run`
and `verify --events`. Doctor and run both use
`--profile standard --modules cpu.mixed,memory.bandwidth` and
`--expect-agent-sha256` with the trusted executable digest. The helper
checks the file independently, then requires the expected digest, target
and release profile in both the preview and the signed result. Keep the
helper and executable from the same package. The agent writes
private state, logs, HTML, keys and results. This plan uses no workload
storage, external endpoints, container runtimes or databases. New sessions
require new output directories. There is no retry loop for a rejected,
failed or incomplete attempt. Preserve it and investigate before a new series.

## Stop conditions and retained evidence

The helper requires a clean service inventory and successful preflight before
each run. It allows warnings for the governor, memory allocation and load
ceiling. Review them before collection. It also checks the actual signed
preflight afterwards. The agent's own safety controls remain active.

On Linux software RAID, keep the visible arrays idle and healthy throughout
the series. The helper checks array names and levels before starting the
agent, at each temperature observation and after it exits. It requests
cancellation if maintenance begins, an array becomes degraded, coverage
changes or a required status becomes unreadable. It also checks the
activity recorded in the signed inventory when present. Preserve any
interrupted attempt and wait for maintenance to finish on its own.
For limitations see [environmental controls](BENCHMARK-METHODOLOGY.md#5-environmental-controls).

Missing cache domains make a memory comparison impossible. The helper
checks coverage before placing load, compares the domains with the first
attempt and checks each signed observation against its preview. Keep
working-set size warnings when the topology itself is known.

Both doctor and an independent reading just before starting must be below
80 °C with more than 10 °C of reported critical margin where available.
The last check and later starts must be within 5 °C above the first
doctor reading. The observer samples readable CPU package, die or CPU
thermal-zone temperatures roughly every two seconds. It checks the
driver and channel label or the thermal zone type at each reading.
It uses limits from the same hwmon channel in millidegrees. Missing
limits at discovery remain visible in the coverage counts. A present
limit outside 40,000 to 150,000 millidegrees is invalid and blocks
this supervised study. Do not repair the value or disable the channel.

In the development version, if no primary source exists, both observers
can use a complete Intel coretemp set. Check the new cpu_core_coverage
record in doctor and the independent temperature logs. Every physical core
must have a valid input, critical limit, cooling maximum and critical alarm
status. The running guard stops immediately on an asserted alarm or an
input reaching its own cooling maximum, even when it is below 85 °C.
A missing core, changed topology, invalid limit or incomplete margin stops
the study. A core peak cannot establish the temperature of the uncore.
See [the sensor contract](experiments/2026-12-15-thermal-sensors.md).

Loss of a reading, a change of identity or critical limit, a reading at
85 °C or above, at most 5 °C to an observed hwmon critical limit or a
wall-time overrun requests cancellation. The same sensors must be
available at the next start. The helper saves valid observations in
`starting-temperatures.json` and `temperatures.ndjson` before testing
the thresholds, including a reading that causes a stop.
The helper bounds each wait by the remaining run time and checks the
deadline again after observation and on exit. A slow system call or
scheduler delay can still defer cancellation. A late exit stays in the
evidence and cannot qualify as an on-time completion.

Sensors can miss short peaks. The observer adds some host activity.
After verification the helper also checks the agent's signed CPU peak and
minimum critical margin against the running limits, including for package,
die and zone sensors. It requires a recorded peak and, when doctor found a
margin, a margin in every telemetry sample. A later failure leaves the
evidence in place and stops the series before the next attempt. These
summary checks cannot prove continuous sensor availability.
Allow up to 90 seconds for a cancelled agent to finalise its files. A hard
termination can leave an incomplete record. Do not restart automatically.

Keep the full directory private. Each attempt records JSON, stderr, exit
codes, elapsed times, temperature observations, evidence checksums and
independent verification where the run produced a bundle and event log.
Raw evidence lives under `state/runs/<run-id>/`. **Never send the state
directory or the signing key.** The summary in `report.json` is unsigned,
can disclose hardware or performance information and requires manual review
before any sharing. No files are transmitted by the helper.

## Verify a complete study

From the trusted package directory on the original Linux architecture,
use the same `opts` and private directory after collection. Keep the
measurements separate from the trusted scripts and executable.

```bash
python3 -I verify-field-study.py "${opts[@]}" ../measurements
python3 -I verify-field-study.py "${opts[@]}" --drift ../measurements
python3 -I verify-field-study.py "${opts[@]}" --review ../measurements
```

All three commands repeat verification. Use `--json` for aggregate counts
instead of a table. The verifier checks the executable against the supplied
SHA-256 before each call. It runs only `verify` on temporary private copies
of the bundle and event log. The study tree stays unchanged. It checks
the recorded checksums, command outcomes, inspection, preflight, observed
temperatures and signed thermal limits. It requires one signing key,
performance inventory and set of comparison fingerprints across five
distinct recordings. The recorded gap from one signed finish time to the
next signed start time must be at least 30 minutes.

The verifier recomputes each analysis, including all 23 metrics per
attempt, then checks the five rows in order and the summary. A missing
attempt, inconsistent reading or symbolic link stops review. Moving the
whole directory without changing its contents is fine. This check is
for the current CPU and memory plan only. It accepts regular files up
to 16 MiB each for the bundle, event log and run output, 4 MiB each for
the report, inspection and doctor, and 1 MiB each for smaller records.
Keep any refusal and the original files for investigation.

The agent signs the run and commits to the event stream. The operator
label, commit, observer logs and report remain unsigned. A consistent
series cannot establish ownership of the key, the physical host, clock
accuracy, actual idle time or absence of missed sensor peaks. A clock
adjustment can produce a timing refusal even after a full wait. Check
the reported scope, degraded modules and guard gaps separately. The
executable digest needs an independent trusted handoff.

## Analysis plan

1. Check all attempts and warnings, including degraded results. The helper
   compares actual worker counts, working sets and signed comparability
   fingerprints. Changing free RAM alone does not invalidate a fixed plan.
   Inspect gaps, frequency, temperature, steal, contention, swap, ISA,
   affinity and NUMA evidence in the local bundles.
2. Each of the 10 CPU and 13 RAM measurements retains two warm-ups, then
   seven or fourteen measurements. Check iteration/pass calibrations against
   the 300 ms target. A work unit is indivisible and can take longer. Record
   the median absolute fractional error of the five within-run median
   durations, counts, outliers and every extension.
3. Give each run one vote. For each metric and host compute the median, range,
   sample standard deviation divided by mean (CV), and 1.4826 times MAD
   divided by median for the five selected medians. Repeat using the first
   seven measured samples per run. Keep both favourable and adverse deltas.
4. The paired first-seven comparison describes sensitivity to the estimator.
   Extra work changes the timing of later metrics. A causal comparison needs
   counterbalanced fixed and adaptive runs on the same host. Five runs give
   limited precision. Keep hosts separate, report missing series and never
   pool repetitions across machines as independent observations.

## Diagnose batch sizing

Per-metric `within_cv` and `within_scaled_relative_mad` describe measured
values in one attempt. They exclude the two warm-ups recorded in
`warmup_ms`. Compare the median and maximum within-run CV with
`selected.cv` across the five runs. All are fractions. A low within-run
CV can coexist with a large shift between runs. Inspect the range of work
counts and the worst absolute timing error alongside the median error.
These fields are additive diagnostics in the unsigned field report.

When rates appear to switch between levels, inspect each attempt's
`interior_gap_fraction`. Sort the measured values, retain adjacent pairs
with at least two observations on either side of the split, then take the
largest (upper − lower) / upper. This excludes a gap caused solely by one
extreme value. For example, five values of 8 and two of 10 give 0.2.
It discards time order. Inspect the original sequence before inferring
drift. This descriptive statistic neither proves distinct modes nor
changes adaptive sampling, outlier handling or scoring.

### Review changes in run order

The packaged verifier can show this table directly with `--drift`.
For a saved report without its recordings, use the matching source
checkout for the following commands or remove the `scripts/` prefix
when running them from a trusted package directory.

```bash
python3 -I scripts/study-field-timing.py --drift /private/path/measurements/report.json
```

The table sorts by `Peak`, the largest CV within a run. `Run` identifies
the first attempt with that peak. Compare `CV7` across the five first-seven
medians with `CV` across the five selected medians. Each run contributes
once, even when it extends to fourteen measurements. `Ext` counts those
extensions. All CVs use the original metric values.

Read `R2` through `R5` in order. Each compares the selected median of that
attempt with run 1. For throughput the change is `current / first − 1`.
For latency it is `first / current − 1`, so a drop from 10 ns to 8 ns
corresponds to +25% performance. Positive means faster in both cases.
Matching endpoints can conceal an intervening slowdown. An unusual
first run affects every comparison. Inspect the original observations
before inferring a trend or a cause.

Even zero between-run CV can hide a noisy attempt. For example, replacing
one of seven identical values of 10 with a 1 leaves the median at 10 and
MAD at zero, but the within-run CV reaches 39.04%. Check the peak attempt,
including outliers and degraded modules, alongside the other four.

All offline analyses require the version map in every `darcbench.field/2`
run to match the report plan. They accept a complete CPU 2.0.0 and memory
4.0.0 series for archival review only. The terminal labels it `Archive only`
and the simulation sets `archive_only` to true while retaining the recorded
versions. The same archive label applies to `darcbench.field/1` reports.
Their summaries lack the version map, so the simulation returns null for
`module_versions`. Check the original signed bundles for those versions
and confirm run order against the attempt directories. The unsigned report
cannot authenticate order. The analyses reject duplicate JSON fields,
missing attempts and changes to units or directions. Keep each series
separate and the output private.

### Review sensitivity in a terminal

```bash
python3 -I scripts/study-field-timing.py --review /private/path/measurements/report.json
```

The table sorts metrics by CV across the five run medians. `Shift` is the
largest possible percentage change to an individual run median if one
measured observation takes a different value. `Run` gives the first
attempt with that maximum. `Ext` counts actual extensions across the five
attempts. Keep this terminal output private.

Each run records the low and high median in `median_after_one_replacement`.
The median is monotone in each observation. Replacing a maximum by a
minimum gives the lower endpoint, and replacing a minimum by a maximum
gives the upper endpoint. These extremes also cover a replacement outside
the observed range at either supported sample count. The calculation
retains seven or fourteen measurements and excludes both warm-ups.

For example, four values of 8 and three of 10 yield a median of 8.
Changing just one 8 to 10 raises it to 10, a 25% shift. This sensitivity
is a deterministic bound at fixed sample count. It gives no probability
of a change and does not replay an adaptive stopping decision. The
measurement and score stay untouched. Earlier reports without these
bounds still support the timing simulation if they include warm-up times.

### Simulate a change to batch size

After checking all five local bundles and their event logs, use the
matching checkout or package to run this optional offline simulation.
It needs a complete report that includes the warm-up durations.

```bash
python3 -I scripts/study-field-timing.py /private/path/measurements/report.json
```

For each metric in each run, keep the original batch when the warm-ups
bracket or touch 300 ms. Otherwise scale the work by 300 ms divided by
the closer warm-up time, limiting the factor to 0.8–1.25. Round to the
nearest whole unit (ties up) and apply the harness bounds of 1 to 2²⁴.
Project the median duration in proportion to the change in work. Report
absolute errors as fractions of 300 ms, counting each metric/run once.
The 10% tail count is descriptive. Keep regressions visible.

The script checks internal consistency only. It cannot authenticate the
report. The projection assumes constant cost per unit and ignores startup
cost, frequency changes and the effect on subsequent measurements.
Use a counterbalanced physical trial with a separate workload version
before adopting any change. This analysis leaves measured rates, the
calibration policy and scoring anchors untouched.

For a separate fixed-work experiment on a variable JSON single-thread
series, see [JSON wall and thread timing](experiments/2026-12-28-json-timing.md).
The `darcbench.json-timing/3` format covers CPU 4.0.0 and compares
monotonic and raw clock intervals. The analyser still reads format `/2`
for CPU 2.0.0, 3.0.0 and 4.0.0 and format `/1` for CPU 1.2.1.
Each trace must use one workload version throughout, including warm-ups.
Keep those private lab traces separate from field attempts.
