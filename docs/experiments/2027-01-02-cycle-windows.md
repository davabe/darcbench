# How much do repeated CPU or RAM cycles differ?

A single benchmark can show a large change between two sections of one
recording. A longer window may reduce that change, or preserve a sustained
shift. This offline experiment measures both outcomes. It fits no score,
does no ranking and makes no claim about future runs.

## Running the check

Use a trusted local rc.3 verifier. Supply its expected SHA-256 from your
build or package review. The last argument is a private directory with
`bundle.json` and `events.ndjson`. Run the commands from the extracted
Linux package. Keep all its Python files in the same directory. In a
source checkout, prefix the script name with `scripts/` and set
`--agent` to the path of your trusted executable.

```sh
python3 -IB study-cycle-windows.py --agent ./darcbench \
  --sha256 "$VERIFIER_SHA256" --table ./recording

# List verified keys, units and directions, one metric per line with tab separators.
python3 -IB study-cycle-windows.py --agent ./darcbench \
  --sha256 "$VERIFIER_SHA256" --list-metrics ./recording

# Inspect a single CPU metric. The default table suggests a key from this recording.
python3 -IB study-cycle-windows.py --agent ./darcbench \
  --sha256 "$VERIFIER_SHA256" --table --metric cpu.mixed/float_matmul.single ./recording

# Keep all metrics and sensitivity checks in a private file.
umask 077
python3 -IB study-cycle-windows.py --agent ./darcbench \
  --sha256 "$VERIFIER_SHA256" ./recording > windows.json
```

Python 3.10 or later uses only the standard library. The verifier runs in
a temporary home on a copy of the two files. No benchmark starts and no
local history is opened. The review reads up to 128 MiB for the bundle
and 256 MiB for events. Allow temporary storage for both copies. The
reader discards the event bytes after verification and hashing. It also
releases the raw bundle before parsing the decoded UTF-8 text. The text
and Python objects can still need more RAM than the original files.
The verifier has 120 seconds. A refusal exits with a nonzero status.
Check the exit status before using redirected output.

Use a completed Custom run on the Endurance schedule with
`cpu.mixed@4.0.0`, `memory.bandwidth@4.0.0` or both. At least two cycles
must have full samples. The check requires a verified release recording,
consistent signed events, reconstructed telemetry, a reproduced score
card, current evidence coverage and only the expected Custom verdict
findings and informational warnings. The original validator can be
`dbv/0.4.0` or `dbv/0.5.0`. Both versions are reported and the findings
must match the current validator. The older validator predates the
storage replay update. These plans contain no storage work.

If a module is degraded, the tool stops and points to the first affected
module and its zero-based cycle after checking the recording and plan.
Review that module's warnings in the original report. The check keeps
the entire recording together. It never silently removes a noisy cycle.
`--list-metrics` checks the plan and samples before printing any keys.
Use the first column with `--table --metric`.

The JSON includes the SHA-256 and size of each input in `inputs`. These
identify the exact bytes copied for verification, including whitespace and
the final newline. Keep the derived report private. A file digest can
link it to another copy. `recorded_agent_sha256` is the signed claim
about the recording build. `verifier_sha256` identifies your verifier.
A difference between those two values is reported in the table. The
study output itself is unsigned. Verify the signer and the original
executable separately before trusting a recording.

## Reading the result

For each metric, take the median of the five measured repetitions in
each cycle. Exclude the warm-up. For each pair of windows of length
`k`, take the median of the cycle medians on each side. Call the two
positive results `a` and `b`. Report the symmetric difference
`100 × (max(a,b) / min(a,b) − 1)`. A change from 100 to 80 and one
from 80 to 100 both give 25%. The count of improvements takes the
metric's direction into account, including lower-is-better latency.

The table compares adjacent, disjoint pairs starting at cycle zero for
`k` of 1, 3, 5, 9, 15 and 31. Within each pair it takes the largest
difference across metrics, then summarises those maxima over pairs.
Inspect the metric count. A broader plan gives more chances for any
one metric to move. Cycle counts are not equal amounts of wall time.
The median gives each pair equal weight. The 95th percentile uses the
nearest rank `ceil(0.95 × pairs)`. With fewer than 20 pairs that is
the maximum. A row without a complete pair omits estimates.

The default table names a metric and a zero-based cycle pair with the
largest difference at `k=1`. Ties use the first pair and then the first
metric in key order. With `--table --metric MODULE/KEY`, each table
row uses only that metric. For single cycles, read the two extra counts
as pairs above 3% divided by all pairs with the same or different work
counts respectively. “No pairs” means that group was empty.

The JSON (`darcbench.cycle-windows/1`) also shows each individual metric.
Counts above 1%, 3%, 5% and 10% use strict comparisons of unrounded
ratios with 1.01, 1.03, 1.05 and 1.10. These are descriptive levels.
The agent's warnings and comparison rules stay unchanged.
`worst_left` and `worst_right` are inclusive, zero-based cycle ranges.
Ties use the first pair. The 3% counts distinguish better and worse
measurements and separate constant from varying work per repetition.
Only the cycles in a pair enter that pair's work check. Differences
with a changed work count do not establish why the count changed.

Each JSON view accounts for its skipped prefix, inter-window gaps and
unused tail. The other views shift the first window by `k` cycles or
leave `k` cycles between the two sides of each pair. For `k` of 1 and
5 the script also recalculates adjacent windows using the first measured
repetition or the median of the first three. Those samples came from
a five-repetition execution. These views measure sensitivity, including
sensitivity to start position. Never add their pair counts together.

## Limits

An uninterrupted run can have slow drift, cluster changes and share
operating conditions across many cycles. Each recording is one run.
A low difference does not establish an effect size, a confidence level
or a minimum duration for a future comparison. Check the timeline and
the conditions recorded by the agent before interpreting a change. For two
distinct recordings use the agent's comparison checks, including the
default same-host policy when testing a change on one machine.
