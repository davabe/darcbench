# Calibration runbook

This is the planned physical qualification procedure in
[Scoring §3.1](SCORING-SYSTEM.md#31-calibration-procedure). Release
0.3.0-rc.3 still uses **uncalibrated** `dbs/0.3.0-dev`. No operator command
in this release turns measurements into official scores.

Use the [field protocol](FIELD-STUDY.md) for the separate experiment on
five or more diverse physical machines. Its CPU and memory work units are
calibrated on each invocation. Those work sizes are different from the
reference levels used for scoring.

## 1. Eligibility

Obtain approval for the machines, maintenance windows, data retention,
network traffic, workloads and eventual disclosure separately. No purchases,
OS changes or credentials are required by this document. Stop if any
condition is unconfirmed. Use three physically distinct, dedicated systems
from at least two vendors. Keep the vendor and physical identity mapping
under the operator's control.

| DARC-REF-1 component | Required target |
| --- | --- |
| CPU | 8 physical cores, 16 threads, x86-64-v3, approximately 3.8 GHz sustained all-core |
| Memory | 64 GB dual-channel DDR5-4800 ECC |
| Storage | Two PCIe 4.0 NVMe datacenter SSDs, software RAID 1, ext4 with `relatime` |
| Network | Symmetric unmetered 1 Gbit/s |
| OS | Debian 12, kernel 6.1 LTS, performance governor and default mitigations |

A server model or marketing specification cannot prove these conditions.
Check local firmware records, memory population, ECC status, CPU topology,
microcode, SMT, kernel, mitigations, governor, affinity, quotas, cooling,
storage members and link provisioning. Record gaps and sources. Verify the
active scratch mount and available space. Never write a raw device, change
RAID, clear caches or disable thermal, security or host maintenance controls.
A virtual machine or a container cannot qualify.

**Storage qualification.** Storage 4.0.0 can bind a whole Linux MD
RAID1 volume with metadata 1.2, two in-sync visible members on distinct
disks and supported bitmap policy. Verify the signed member extents and
independently confirm the physical drives, interface, health and topology.
The [storage study](experiments/2026-12-15-storage-evidence.md) describes
the evidence and its limits. A valid layout outside this subset can
still be unresolved. Hold affected anchors for review. Do not replace
the target with one disk or infer a binding from an inventory label.

### Quick inventory check

The packaged [check-reference.py](../scripts/check-reference.py) reads one
redacted `--json inspect` result without starting a benchmark, contacting a
measurement service or collecting extra data. Use a trusted kit. From its
directory, run the following as a regular user.

```bash
set -eo pipefail
./darcbench --json inspect | python3 -I check-reference.py
```

For an existing inspection, use `python3 -I check-reference.py --json inspect.json`.
Both formats use fixed check labels. Exit 1 identifies observed mismatches.
Exit 2 means the input could not be screened. Exit 0 means no recorded
mismatch was found. **Every case still requires manual review.** Resolve
all unconfirmed conditions before running Deep. Neither a redacted,
unsigned inventory nor a machine name establishes eligibility. The screen
checks the visible CPU allocation, the governor of one observed CPU,
the system classification, OS and visible Linux MD activity. A positive
MD mismatch count warrants a separate review. Only the signed storage
observation can connect the workload's open file to a mount and its
backing slots. Confirm the physical devices independently.

## 2. Provisioning review

Only use a dedicated test environment, isolated from customer services.
Use a non-root account, a private empty working directory (mode 0700) and
a new agent state directory per attempt. Prepare the same authorised
release package for all hosts. Check the reviewed commit and both archive
and executable SHA-256 against the trusted handoff. See the
[release process](RELEASE-STRATEGY.md). Retain target, toolchain, version
and artifact hashes. Never substitute a locally optimised build.
Keep the `darcbench-core-layout/1` line from each static agent build log
alongside the hashes. Compare its section count and digest only within
one target. A change calls for a [placement review](experiments/2026-12-30-build-sensitivity.md#record-the-kernel-layout).
Matching layouts still require the same trusted executable for all runs.

- Confirm the intended PHP CLI and Node.js interpreters and record versions
  and configuration. Use dedicated benchmark installations only.
- Provision a dedicated local container runtime and isolated cache. Docker
  plans publishing loopback ports require Engine 28 or newer. Verify socket
  access, namespace isolation, cgroup enforcement, memory and swap limits,
  storage driver, scratch, store and staging capacity. Docker daemon access
  can grant control over the host. Never grant privileges just to pass a run.
- Stage the exact image digests for postgres, valkey, busybox, mariadb,
  wordpress and wordpress-cli from the same revision's
  [image allowlist](../crates/darcbench-modules/src/container.rs).
  The agent does not pull images or target a host database. Confirm that
  the runtime can resolve the pinned references locally. Avoid changing a
  runtime or fetching anything between measured attempts.
- Review the [network services](../crates/darcbench-modules/src/network_endpoints.rs)
  and operator terms before any Deep run. Deep contacts external measurement
  endpoints and exposes the connecting IP. Each run limits **decrypted HTTP
  response bytes read** to 512 MiB. Ten runs allow up to 5 GiB per host at
  this layer. DNS, requests, TLS and transport overhead are additional.
  Stop if traffic is unauthorised, billable, refused or subject to tighter
  limits. Local-only or subset results cannot replace the reference plan.
- Check the [resource estimates](BENCHMARK-METHODOLOGY.md), free space and
  write endurance budget for the whole campaign. The largest Deep storage
  fixture permits up to 26,048 MiB of logical storage workload writes per
  pass. Runtime, container, result and filesystem writes are additional.
  Preflight checks cannot reserve resources against other activity.

## 3. Preview each attempt

Use a separate, supervised attempt directory for each run. Keep all raw
files private. In a Bash shell set `AGENT` to the absolute path of the
verified executable, `AGENT_SHA256` to its trusted lowercase digest and
`ATTEMPT` to a new absolute directory under the private campaign directory.
Leave at least **30 idle minutes between attempts**, longer if the host
has not cooled or queues and background activity have not settled. Record
idle duration before every attempt.

```bash
set -euo pipefail
umask 077
test "$(id -u)" -ne 0
printf '%s  %s\n' "$AGENT_SHA256" "$AGENT" | sha256sum --check --strict
mkdir -m 700 -- "$ATTEMPT"
cd -- "$ATTEMPT"
agent=("$AGENT" --home "$ATTEMPT/state" --json)
"${agent[@]}" inspect >inspect.json 2>inspect.stderr
"${agent[@]}" doctor --expect-agent-sha256 "$AGENT_SHA256" --profile deep >doctor.json 2>doctor.stderr
```

Check the exit status and read both reports. Require a successful preflight
for **Deep**, the full module list, no blocking findings, complete service
visibility, no production signals and sufficient thermal and resource
headroom. Confirm the actual workload, conditions, warnings and external
traffic are approved. Some runtime checks occur only when the workload
starts. A passing preview cannot establish these later facts. Leave the
original settings and every refusal in place.

## 4. One supervised run

Only proceed after eligibility, readiness and operator approval. In the
same shell use the exact plan from the preview. Monitor temperatures,
throttling, competing load, swap, resource limits and write volume. Stop
on any unsafe condition. The following commands record non-zero exits
without starting a subsequent run.

```bash
run_status=0
"${agent[@]}" run --expect-agent-sha256 "$AGENT_SHA256" --profile deep >result.json 2>run.stderr || run_status=$?
printf '%s\n' "$run_status" >run.status
shopt -s nullglob
runs=(state/runs/run_*)
test "${#runs[@]}" -eq 1
bundle="${runs[0]}/bundle.json"
events="${runs[0]}/events.ndjson"
sha256sum "$bundle" "$events" >evidence.sha256
verify_status=0
"${agent[@]}" verify "$bundle" --events "$events" >verification.json 2>verify.stderr || verify_status=$?
printf '%s\n' "$verify_status" >verify.status
sha256sum --check --strict evidence.sha256
test "$run_status" -eq 0
test "$verify_status" -eq 0
```

Inspect the verified signed plan, workload versions, environment and
effective CPU and memory allocation. Require a completed full run, all eleven
modules, expected units and sample counts, known contracts, consistent
telemetry, original score reproduction and a matching score card. Inspect
degraded outcomes, route changes, missing evidence and storage attribution.
A valid signature binds the data to a signing key. It cannot establish
physical identity, trustworthy service isolation or calibration.

Preserve every bundle, event stream, preview, stderr and status, including
failed or incomplete attempts. Preserve evidence when no bundle was written.
Keep signing keys, account credentials and identifying host details local.
Do not publish or upload material from this workflow. Investigate unsafe,
ineligible or failed attempts and record the disposition before proceeding.
Avoid selecting favourable replacements. A change in build or conditions
requires a separately declared series.

## 5. Analysis and review

1. Require ten full Deep runs on each of the three qualified hosts. Publish
   the inclusion rules before the campaign. Report all attempts and gaps.
   Inspect thermal, route and temporal trends and retain every outlier.
2. For each metric calculate one summary per run under the original workload
   contract. Use the median of the ten run summaries on each host. Use the
   median of the three host medians as the candidate anchor. Do not give an
   extended repetition series extra weight.
3. Calculate sample standard deviation divided by the mean across the three
   host medians. Reject a proposed anchor with CV above 5%, missing or
   nonpositive values, unresolved comparability or inadequate evidence.
   Investigate instability within hosts as well. Ten repeats cannot turn
   three hosts into 30 independent hosts.
4. Report sensitivity to SHA acceleration, working sets, loopback copy,
   dependent request paths and route choice. Calibration estimates levels.
   Weights, score caps, validation and workloads require their own review.
5. Preserve both historical models and the [original corpus](../corpus/2026-08/).
   Only introduce approved anchors under a new model with regression tests
   and independent rescoring. The planned calibrated release requires an
   approved public evidence set and reproducible methods. Resolve disclosure
   and privacy constraints before recruiting reference hosts. A private
   exploratory bundle cannot be silently promoted or rewritten.

### 5.1 Offline screening

Use [calibration.py](../scripts/calibration.py) from the reviewed RC3
checkout with Python 3.11 or later. Work on a private, immutable copy of
the verified evidence. Each directory needs only `bundle.json` and
`events.ndjson`. Leave the agent's private state on the host. Keep the
original checksums, statuses and full attempt log separately for review.

Create a CSV with one row per included run, in chronological order within
each host. Use distinct pseudonyms for the physical hosts and consistent
pseudonyms for their vendors. Use lowercase ASCII letters, digits, hyphens
and underscores, starting with a letter, up to 32 characters. Directories
are relative to the CSV and must stay under its directory. The first two
rows might look like this.

```csv
host,vendor,directory
h01,v01,h01/attempt01
h01,v01,h01/attempt02
```

Provide exactly ten rows per host for at least three hosts and at least
two vendors. Predeclare any expansion beyond three hosts. Every included
host has equal weight. Keep extra runs for a separately declared analysis.
Before selecting machines, document the population of interest, how the
machines will be chosen and the planned host count per vendor. See the
[reference design review](experiments/2027-01-02-reference-design.md)
for examples of what a small sample can miss.
Use the same trusted executable and SHA-256 as in §3. The script checks
the digest before each invocation of `verify --events`. It uses private
copies of both files, a fresh home and a 64 MiB screening limit per file.
Keep the temporary directory on approved storage. Both receipt modes
release the event buffer and raw bundle before building the Python
objects. The parser uses the same verified snapshot, even if the
source directory changes later.

```bash
umask 077
python3 -B scripts/test-calibration.py
python3 scripts/calibration.py "$CAMPAIGN/manifest.csv" \
  --agent "$AGENT" --sha256 "$AGENT_SHA256" >"$CAMPAIGN/screening.json"
```

For an internal audit, add `--input-receipts`. The optional `input_receipts`
object lists the size in bytes and SHA-256 of `bundle.json` and `events.ndjson`
as supplied to the verifier. There is one list per host alias, in manifest
order for that host. Item 1 is its first run. The receipts contain no
directory names. Keep them private because they can link the report to a
particular recording. They identify the exact files, including whitespace.
They do not authenticate a host or replace signature verification.

| Exit | Interpretation |
| --- | --- |
| 0 | The batch passed the automated checks. Manual review remains mandatory. |
| 1 | The JSON report lists every anchor above 5% between-host sample CV in `rejected_by_cv`. Withhold those anchors. |
| 2 | A prerequisite, artifact or evidence check failed. Inspect stderr and the attempt log. Discard any empty or partial output file. |

The script requires a complete Deep plan, the RC3 x86-64 musl release,
bare-metal scope, local and offline verdicts from `dbv/0.5.0`, and
verification of the signature, event stream, telemetry, original card and workload
contracts. It rejects duplicate run IDs and bundle or event digests,
intervals below 30 minutes, within-host changes in environment digest
or workload fingerprint, and missing, duplicate, nonpositive or
inconsistently labelled anchor measurements.

Each verified recording is screened again. A reported platform,
service risk, CPU or OS conflict stops the batch. The two workloads must
use 16 workers each. The storage observation must show ext4, `relatime`
and a two-member RAID1 with metadata 1.2 on distinct NVMe slots matched
to the inventory. A valid single-disk result cannot pass this check.
`reference_review_by_host` counts unconfirmed conditions, runs reporting
an MD mismatch and runs with guard limitations. The last count includes
the expected suspension of load checks for container workloads. Inspect
the original messages. The shortest observed rest is rounded down to
seconds for display only. Admission compares all signed timestamp digits.

The report counts coverage for all 91 catalogued metrics. It takes each
verified run's `value` for the 80 current anchors, including two diagnostic
downloads. It reports host medians, within-host sample CVs, the median of
host medians and their sample CV as a fraction. Only the between-host CV
is tested against `0.05`. An absent unanchored diagnostic remains visible
in coverage. A median reported for a rejected anchor is for investigation.

Each anchor has the following descriptive sensitivity checks. The primary
estimate and CV use all ten observations per host regardless of these results.

| Field inside `sensitivity` | Interpretation |
| --- | --- |
| `omit_one_run_per_host` | Minimum and maximum candidate median after dropping any one reading independently from each host. The remaining nine have the original fifth or sixth ordered reading as their median. |
| `omit_one_run_cv` | Recalculate between-host CV after leaving out just one run in the entire campaign. Each host contributes one median, including the host with nine values. Report the number of checks, the CV range and which omissions change the 5% decision. |
| `omit_one_host` | Range of candidate medians after leaving out each host in turn. A smaller campaign cannot replace the declared one. |
| `late_over_early` | Median of the last five values divided by the median of the first five for each host. A ratio above one means higher raw values, including for latency. |

The top-level `hosts_per_vendor` counts physical host aliases for each
provider. Inspect each anchor's `sensitivity.vendor` alongside those counts.

| Field inside `vendor` | Interpretation |
| --- | --- |
| `median_by_vendor` | Median of the host medians within each provider. |
| `median_of_vendor_medians` | Median of those provider values, giving each provider one vote. |
| `median_without_vendor` | For each provider, omit its entire group and take the median of all remaining host medians, giving each remaining host one vote. |

The last calculation can leave just one host. It describes sensitivity to
the provider mix. It does not repeat the CV test, approve a smaller
campaign or estimate a provider effect. All values use the original
metric unit, including for latency. The primary estimate keeps equal
weight per host regardless of provider.

Use `sensitive_to_one_run` to find the metrics where omitting a single run
changes the decision at least once, in either direction. In
`omit_one_run_cv`, `changed_runs` lists the affected one-based run
numbers by host, in manifest order. `changed` counts those cases,
`checks` counts every omission, including equal values, and `range`
gives the minimum and maximum CV as fractions.

For example, ten readings alternating between 94 and 96 on the first host,
ten 100s on the second and ten 105s on the third give medians 95, 100
and 105. The full CV is exactly 5%, which passes. Omitting any one of
the five 96s makes the first median 94 and takes the CV above the limit.
Investigate those measurements. Keep the primary decision and all the
original data. An omitted run would leave an incomplete campaign.

These ranges describe the recorded data. They carry no confidence level
and cannot justify removing an observation.

**Manual review remains mandatory.** Confirm the host and vendor mapping,
hardware, privileges, approved build provenance, working conditions,
clock accuracy and actual idle time. Reconcile every row against the
full attempt log and inspect failures, missing samples, warnings, route
changes, storage identity, within-host variation and any modules in
`different_fingerprints_across_hosts`. Resolve comparability before using
any affected anchor. Do not infer independence from a run ID, signing
key or environment digest. Screening cannot approve a public release,
change a score or establish physical calibration.
