# Interpreter memory during a run

DARCBench budgets 128 MiB for PHP and 256 MiB for Node before starting
work. Previously a process could keep considerably more resident memory
until it finished or hit the wall clock timeout. An interpreter's own heap
setting does not describe the whole resident set.

The supervisor now reads the direct process's `VmRSS` in its existing
exit loop. Above the estimate, it stops the private process group, waits
for the leader and ends the attempt. The first reading is due after
50 ms. A successful run records the policy, successful readings and
unavailable readings. The verifier checks that those counts fit within
the module duration. Neither count changes scores.

## Guests and controls

Each case started in a fresh x86-64 Linux guest with two emulated CPUs,
5 GiB RAM and no network adapter. The workload ran under UID 1000 or
root. The guests contained PHP 8.4 and Node.js 22. An external reader
verified the signed bundle, complete log and recomputed score card after
shutdown. The guest workloads used Quick sampling. No timings from these
guests enter the reference model.

Test-only startup files touched 160 MiB in PHP or 296 MiB in Node and
held the allocation for about a second. Marker files distinguished entry
into that block from completing the hold. The control (`82284d2`) finished
the allocation in both interpreters. Both published seven metrics when
the excess occurred in the first workload. In a separate description
control, Node rejected an unexpected script path after the hold. The
description check alone cannot detect excess memory.

## Results

Each row covers both interpreters under both accounts with the candidate
static executable.

| Allocation triggered during | Cases | Outcome |
|---|---:|---|
| Strict local version check | 4 | Doctor refused, run signed a refusal before starting a module |
| Interpreter description | 4 | Precondition failed, no metric reported |
| First calibration | 4 | Workload failed, no metric reported |
| Measured JSON repetition | 4 | Four positive samples retained, one failed attempt, no subsequent repetition |
| First cold start warmup | 4 | 36 positive samples retained, failed cold start, no subsequent invocation |
| No injected allocation | 4 | Seven metrics per module, strict readiness passed |

All 20 excess cases reached the allocation block and stopped before
writing its completion marker. Each produced an invalid, verifiable
record with no published metrics. A separate lifecycle test uses a
waiting descendant and checks that its delayed write never occurs.

## Limits of this check

A resident reading can include shared mappings. A short spike or memory
held by another process can escape the checks. Reading may fail when
procfs is restricted or a process exits between the wait and the read.
An observed excess can arrive too late to protect the rest of the host.
The agent leaves PHP and V8 configuration alone. Operators who require
hard limits should isolate the run and budget for the whole machine.
See [runtime isolation](../adr/0013-executing-a-discovered-runtime.md).
