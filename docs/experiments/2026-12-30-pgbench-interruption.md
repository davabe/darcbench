# What survives an interrupted PostgreSQL workload?

## Before readiness

In a disposable guest with no external network, interrupt only the first
`pg_isready` probe. A separate observer confirms the full ID of the sole
run-labelled service and checks the image ID against the pinned PostgreSQL
image before stopping that service. Hold the probe until the intervention
is confirmed. This keeps the observer outside the individual probe timeout.

The signed failure reported an exit of 137 before readiness. It reported
no memory kill, metric, partial transaction count or total score. The
agent returned 1. Offline verification returned 3 for an invalid run with
a valid signature, 23 consistent events and matching telemetry and score
recomputation. The engine retained no containers, volumes or custom
networks. An earlier attempt that reached the workload without a confirmed
intervention was excluded from this check.

## After readiness

Can an operator distinguish an interrupted write from a slow write and
still recover evidence of an earlier successful read? This experiment
exercises `database.oltp` 2.1.0, the verifier and the report readers. It
does not estimate machine performance or the probability of running out of
space in normal use.

### Fixture

- Two separate boots of a disposable x86-64 Linux VM under QEMU TCG, two
  virtual CPUs and 6 GiB of memory. The VM has no external network or host
  data mounts. Each boot starts with a fresh Docker 29.1.3 daemon and
  state. A regular user runs the same static executable on both boots.
- Import the pinned image from the agent's allowlist before running the
  test. Verify the digest of the index and its selected manifest. This
  run used PostgreSQL 17.11 on Debian.
  - Index `sha256:84560e3b9c6874893fc4e2854f5dc3e7c1a37bc9d1dfd7a8c641310ae22ba5ad`
  - Linux amd64 `sha256:07edf880f0cf3f742c990d23faf92cb19e84923a8bce30f7d8e1a8ab63cae7b3`
- Require working cgroup v2 limits. The service gets 1 GiB of memory,
  zero swap, a 512-task limit and a 512 MiB data tmpfs. With swap limiting
  unavailable a preliminary run stopped before measuring. Do not bypass
  that refusal.
- Use `doctor` and `run` with `--profile standard --modules database.oltp`.
  Keep scale 10 and the four 20-second phases. Throughput uses eight
  clients. Scheduled latency uses four clients at 200 transactions per
  second.

### Paired checks

1. **Control.** Leave the service untouched. All four phases completed
   with twelve metrics. The agent flagged schedule lag and marked the
   module degraded. Retain that warning when reviewing the control.
2. **Injected interruption.** Only in the disposable guest, locate the
   single labelled container for this run. Verify the exact image, service
   UID, PostgreSQL version, tmpfs mount type and capacity. Observe the
   select-only pgbench process until it exits. As the service user,
   allocate a separate file on that tmpfs up to its remaining capacity,
   capped at 256 MiB. Confirm zero free blocks. Abort the experiment if
   any check fails or if timing misses the intended phase. Never apply
   this fixture to a persistent database.
3. **Review.** The write throughput process exited with status 2 and
   explicitly reported no space left. The agent stopped with exit 1.
   Only the completed read remained in `pgbench_partial`. There were no
   metrics, subsequent phases or total score. The failed recording passed
   signature, score recomputation, evidence and event checks. Its local
   verdict was invalid and `verify` returned 3. Both guests had no
   containers or volumes left after the test.

Reopen the failed recording from a fresh agent state. Compare the read
transaction count and rate in `report --diagnostics` with the retained
phase. Check the human-readable summary, HTML and authenticated recording
view for the same stage and reason. The recording view used one GET for
the review and showed no run controls at widths from 320 to 1366 pixels.

An explicit pgbench diagnostic is a claim made by the recorded process.
Only the independent free-block observation established that this guest
ran out of space. The fixture cannot establish whether WAL growth alone
would exhaust the same budget on a fast system.
