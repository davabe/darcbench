# CPU sensitivity to a change of executable

## Question

Can a rebuild change a CPU rate when the workload contract and effective
worker count stay the same? A release decision needs this information before
pooling any measurements. The [offline study](../../scripts/study-build-drift.py)
looks for sensitivity to a build in a four-run crossover. The output is an
unsigned lab diagnostic. It grants no exception to the signed hash check in
`darcbench compare`, produces no score and cannot establish host qualification.

The motivating case involved two static x86-64 RC3 executables with the
same Rust, Zig and lockfile. Their CLI and reporting code differed.
Rebuilding from each revision reproduced its original executable digest.
The compiled Rust object for `darcbench_core` matched byte for byte across
revisions. Its linked code occupied different addresses. Fresh processes
reproduced the direction of the single-worker JSON change seen in repeated
Endurance cycles. A low within-run CV cannot establish agreement between builds.

## Collect one block

Use one idle, dedicated physical Linux host with a working CPU temperature
sensor and critical margin, no production activity and no competing study.
Retain the physical assignment separately. Matching inventory digests do
not identify a particular chassis. The four state directories may have
different signing keys. Review provenance and the executable digests from
independent trusted build records before executing either image.

1. Name the baseline A and the candidate B before testing. Choose ABBA or
   BAAB. Repeat in the other order for a second block when possible.
   Do not rearrange runs after seeing the results.
2. For each position use an ordinary account, a fresh private state
   directory and a new process. Inspect the machine and check the exact
   executable independently. Run a preview with the same plan. Review
   findings, including the CPU allocation and governor.
3. After admission, measure with Standard sampling and an explicit
   `cpu.mixed` subset. Monitor temperature and host load throughout.
   Allow the machine to return to idle and cool between observations.
   Keep unsuccessful observations. Start a new complete block if needed.
4. Keep the entire run directory with the original `bundle.json` and
   `events.ndjson`. A single verification requires both. Keep state keys
   private and outside any exported evidence.

Example for one position, with absolute paths and the expected lower-case
executable digest in the shell. Review the preview before starting the run.

```bash
set -euo pipefail
umask 077
printf '%s  %s\n' "$EXPECTED" "$BINARY" | sha256sum --check --strict
mkdir -m 700 -- "$POSITION"
plan=(--profile standard --modules cpu.mixed --expect-agent-sha256 "$EXPECTED")
"$BINARY" --home "$POSITION/state" --json inspect > "$POSITION/inspect.json"
"$BINARY" --home "$POSITION/state" --json doctor "${plan[@]}" > "$POSITION/doctor.json"
```

```bash
"$BINARY" --home "$POSITION/state" --json run "${plan[@]}" > "$POSITION/result.json"
```

Older RC3 builds predate the executable option. For archival evidence use a
current verifier, the recorded digests and the original signed artifacts.
Do not rewrite old bundles.

## Analyse in the terminal

Run from a checkout with Python 3.11 or newer. The four arguments are run
directories in time order. Use an independently verified current agent. The
two producer executables need not be present for this offline step.

```bash
study=(python3 -IB scripts/study-build-drift.py
       --agent "$VERIFIER" --sha256 "$VERIFIER_SHA256"
       --baseline "$A_SHA256" --candidate "$B_SHA256"
       "$FIRST" "$SECOND" "$THIRD" "$FOURTH")
"${study[@]}" --table
"${study[@]}" > private-study.json
```

The reader requires two distinct known producer hashes, successful offline
verification including telemetry replay, a completed CPU 4.0.0 module,
all ten sampled metrics, only informational module notes, a consistent
inventory and workload fingerprint, distinct run and evidence identifiers
and non-overlapping times in the supplied order. It accepts the expected
missing-module findings for this custom subset. A different validator,
a missing temperature margin, an extra finding or evidence above 16 MiB
of bundle or 32 MiB of events stops the study. The bounds are for one
Standard CPU pass. Use individual verification for other plans.

## Read the results

Each adjacent pair reports `100 × (B/A − 1)` on the signed throughput
medians, with B always in the numerator. The combined change uses the
geometric mean of the two ratios. Each run has equal weight even when
adaptive sampling extended a series from seven to fourteen observations.
The first-seven column repeats the calculation before any extension.
Warm-ups never contribute.

For each run, bound its median by independently replacing **one** measured
value at the original sample count. The lower combined bound uses both
B minima and both A maxima. Reverse those choices for the upper bound.
The table marks a row when the two pairs have different signs, either is
flat, or the bounds include zero. This is a sensitivity check. These limits
have no confidence level and repeated samples within a process are dependent.

Review the JSON for gaps between runs, temperature, external CPU load,
hardware steal, swap, repetition counts, work per repetition and CV. The
summary omits run IDs, absolute dates, paths, key identifiers and inventory
digests. Keep the reported rates and executable hashes private. An ABBA
block can reduce time-order bias but cannot exclude frequency changes,
interruptions, calibration effects or changing background work.

## Separate code placement from workload changes

For a controlled linker experiment, keep the exact target objects, link
command and input order. Check that relinking with a map still reproduces
the original executable before interpreting addresses. An unstripped
diagnostic image alone need not have identical code.

Insert unreachable alignment space before and after the workload object.
Keep the total at 64 bytes and vary the leading amount through 0, 16, 32,
48 and 64 bytes. Compare only variants with matching total space. The
endpoints keep the same offsets modulo 64 and help test whether that
single offset explains the observations. Verify input-section addresses
from the linker maps. All sections outside the intended code region must
keep their locations. The code bytes within that region must match after
excluding only the relocation fields recorded in the original object.
Identical objects alone do not verify that final link condition.

Repeat the placements using the [fixed-work timing probe](2026-12-28-json-timing.md).
This control uses a separate process and 2,048 operations per observation.
It can show a placement effect without adaptive batch sizing, other kernels
or the agent. Its linked code differs from the shipped executable. Neither
control alone identifies a particular cache, branch predictor or processor
event as the mechanism.

## Record the kernel layout

After checking the linked agent against its map, `scripts/build-static.sh`
prints a single `darcbench-core-layout/1` line with the target, section
count and SHA-256. Retain it with the executable digest. The separate
JSON timing probe has a different link graph and omits this line.

The digest input starts with the ASCII line `darcbench-core-layout/1`.
For each nonempty `.text*` input section belonging to `darcbench_core`,
in link order, append one line of three unsigned decimal integers separated
by single spaces. They give the byte offset from the first such section,
size in bytes and alignment in bytes. Terminate every line with LF.
Paths, symbols, absolute addresses and instruction bytes are excluded.

Compare only builds for the same target. A changed digest can locate a
build that needs a closer look even when all crate boundaries remain
aligned. A matching digest can miss instruction changes, different code
in other crates and runtime placement effects. It cannot establish equal
performance or justify pooling different executable hashes.
