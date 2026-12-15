# Calibration runbook

This is the planned physical qualification procedure in
[Scoring §3.1](SCORING-SYSTEM.md#31-calibration-procedure). Release
0.3.0-rc.1 still uses **uncalibrated** `dbs/0.2.0-dev`. No operator command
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

**Storage qualification.** Storage 3.1.3 can bind a whole Linux MD
RAID1 volume with metadata 1.2, two in-sync visible members on distinct
disks and supported bitmap policy. Verify the signed member extents and
independently confirm the physical drives, interface, health and topology.
The [storage study](experiments/2026-12-15-storage-evidence.md) describes
the evidence and its limits. A valid layout outside this subset can
still be unresolved. Hold affected anchors for review. Do not replace
the target with one disk or infer a binding from an inventory label.

## 2. Provisioning review

Only use a dedicated test environment, isolated from customer services.
Use a non-root account, a private empty working directory (mode 0700) and
a new agent state directory per attempt. Prepare the same authorised
release package for all hosts. Check the reviewed commit and both archive
and executable SHA-256 against the trusted handoff. See the
[release process](RELEASE-STRATEGY.md). Retain target, toolchain, version
and artifact hashes. Never substitute a locally optimised build.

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
"${agent[@]}" doctor --profile deep >doctor.json 2>doctor.stderr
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
"${agent[@]}" run --profile deep >result.json 2>run.stderr || run_status=$?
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
