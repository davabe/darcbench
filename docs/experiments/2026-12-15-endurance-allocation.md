# Endurance under changing CPU allocations

## Hypothesis

Preserving only the tightest CPU-equivalent rate can hide a change of
replenishment period, burst allowance or ancestor quota. Sampling the
orchestration thread can also miss a different affinity mask on a runtime
worker. Either could let two cycles with different scheduling conditions
enter one retention comparison.

This test asks whether the guard triggers. It cannot estimate a performance
effect or establish how often a hosting provider changes those controls.
A stop is conservative even when another limit remains binding.

## Protocol

Use a fresh, disposable x86-64 QEMU guest for each case, two emulated
CPUs (TCG), kernel 6.8.0-155-generic, no network device, a private tmpfs
state directory, cgroup v2, a 512 MiB child memory cap and no swap.
Use an unprivileged worker with cleared capabilities. The guest supervisor
configures only this test's private cgroup. Keep all safeguards enabled.
Inside that group, run the following commands.

```sh
darcbench doctor --profile endurance --duration-minutes 2 --modules cpu.mixed --json
darcbench run --profile endurance --duration-minutes 2 --modules cpu.mixed --no-tui
darcbench verify "$run/bundle.json" --events "$run/events.ndjson" --json
```

Here `run` denotes the resulting run directory. Confirm two effective CPUs
in preflight except for the cpuset case. Two seconds after the first CPU
module start, signal the supervisor to change one control. It polls every
150 ms. The affinity case uses the unprivileged parent to narrow only the
busiest non-leader thread of its own benchmark child. Verify the leader
still sees both CPUs. Do not use these interventions on a production host.

Start with 200,000 µs of quota per 100,000 µs period and zero burst.
For the ancestor case add a parent with a 300,000 µs quota. For the cpuset
case start on CPU 0 with 75,000 µs per 100,000 µs period. No control is
changed on the host. Inspect the module attempts, reason, event prefix,
recomputed score and signature even when the run exits 130.

| Intervention | Earlier observation | Revised guard | Signed outcome |
|---|---|---|---|
| Change quota and period to 1,000,000 / 500,000 µs | Finished 11 cycles, 660 samples, 115.72 s | Stopped in first attempt, 4.31 s | Invalid |
| Narrow coordinator from CPUs 0,1 to 1 | Stopped during second attempt, 15.06 s | Stopped at end of first, 14.05 s | Invalid, 60 samples retained |
| Raise burst from 0 to 50,000 µs | Unpaired | Stopped in first attempt, 4.28 s | Invalid |
| Raise parent quota from 300,000 to 400,000 µs | Unpaired | Stopped in first attempt, 4.28 s | Invalid |
| Lower quota to 100,000 µs | Existing control | Stopped in first attempt, 4.30 s | Invalid |
| Move one-CPU cpuset from 0 to 1 | Existing control | Stopped in first attempt, 4.25 s | Invalid |

Elapsed seconds are guest wall time from launching the CLI to exit.
Each case ran once per indicated build. No interval or speedup follows
from these numbers. In the coordinator case the earlier sampler eventually
observed the changed mask. The revised run specifically recorded detection
on the coordinator and retained the completed work as degraded.

A separate unchanged control ran two complete cycles of CPU, memory and
storage with the same two virtual CPUs, no finite CPU quota and the same
two-minute target. It finished in 155.92 s with 208,724 KiB peak process RSS.
Both storage results were degraded on tmpfs, even with a successful direct
I/O probe. The second CPU cycle reported two bands in integer sort. All six
contracts verified. These timings include emulation and concurrent host
work. They provide no storage media, calibration or hardware stability data.

## Traceability and limitations

The local experiment used release binaries from two source trees. Each
guest retained its original bundle and events in the private study.
The fingerprints below identify the exact executable and tracked content.

| Build | Git tree | x86-64 musl SHA-256 |
|---|---|---|
| Earlier | `4ea04964b4f6409e3152736e625df127b2aed251` | `2095e0c702f4d170234c2b221240d5858352f338da1aee0b84c36a6cc2a3ce6c` |
| Revised | `f477b8967b97ecaefddd0d7d7102443b6e4281f7` | `d1700e6e0907e99a6e68c36b1381546b17ace5464e5b6cde1ad7c473fb65ccae` |

The [CFS bandwidth controls](https://docs.kernel.org/scheduler/sched-bwc.html)
and [cgroup v2 CPU interface](https://docs.kernel.org/admin-guide/cgroup-v2.html#cpu)
define quotas, periods and optional burst allowances. DARCBench records
finite budgets in order from the calling thread's visible group to the
visible root. It stores no paths. The signed environment digest includes
the list only when present, preserving older digests. A missing list can
indicate an older producer or unresolved discovery. An empty list means
no visible finite CPU budget.

The new checks bracket the module on its coordinator, outside individual
timers. They supplement cycle boundaries and periodic sampling. They can
miss a short-lived change between observations, a change confined to a
child worker, an invisible ancestor, or migration between groups with
identical visible budgets. Quota and burst files are separate reads. A
concurrent reconfiguration can yield an inconsistent pair and a conservative
stop. No observation identifies a provider's credit balance or proves why
throughput fell.

## Quick single-pass follow-up

**Hypothesis.** Checking only Endurance boundaries misses changes during
a single pass. Checking only the start and finish also misses a period
change that reverts before the last sample. Look for an explicit CPU
allocation warning in both the event log and the module result.
High variance and a short calibration are separate outcomes.

Use the same disposable guest setup and initial 200,000 / 100,000 µs
quota. Boot a fresh guest per cell and keep two virtual CPUs. Run
`doctor --profile quick --modules cpu.mixed --json`, then
`run --profile quick --modules cpu.mixed --no-tui`, once per guest.
After seeing the CPU module start, wait 300 ms and signal the private
supervisor, polling every 150 ms. For the transient case, restore the
initial quota after four guest seconds. Confirm the final `cpu.max`
readback. Verify the original log and bundle together as above.
The supervisor and scheduler introduce timing uncertainty.

The first block used A in table order followed by B in reverse. The
second used A in reverse followed by B in table order. The table counts
attempts with an allocation warning and attempts with **any** degrading
warning. The two counts overlap. Durations are the original signed
`run.duration_ms` converted to seconds, in block order.

| Quota / period in µs | A allocation | B allocation | A degraded | B degraded | A seconds | B seconds |
|---|---:|---:|---:|---:|---|---|
| 50,000 / 100,000 | 0/2 | 2/2 | 2/2 | 2/2 | 57.79, 45.93 | 43.83, 45.27 |
| 200,000 / 100,000 unchanged | 0/2 | 0/2 | 1/2 | 0/2 | 13.61, 16.04 | 13.46, 13.18 |
| 1,000,000 / 500,000 | 0/2 | 2/2 | 0/2 | 2/2 | 13.18, 13.85 | 13.72, 13.78 |
| 1,000,000 / 500,000 transient | 0/2 | 2/2 | 1/2 | 2/2 | 13.12, 14.05 | 17.49, 13.45 |

All 16 runs finished with the Custom verdict for a subset. Each retained
ten warm-ups, 50 measured repetitions and ten metrics. B produced exactly
one allocation event and one matching warning in each exposed attempt.
The unchanged A control with a downgrade had high variance. Two throttled
cases recorded short `json_roundtrip.multi` observations of 19.0 ms (A)
and 17.7 ms (B). Both remain in the evidence. All signatures, scores,
metric evidence and event logs verified.

These two blocks exercise detection and preservation. They cannot
estimate sensitivity in production, overhead or performance changes.
The builds include other reporting and validation changes. Emulation,
concurrent host work and the intervention itself affect elapsed time.

| Build | Git tree | x86-64 musl SHA-256 |
|---|---|---|
| A | `82c430d1faea6d96a9faff0682996e2789334f04` | `ad2c8fc64ad45fad404e7f3d9155ad3ff1a15f5a159586b04da1bc711fae807f` |
| B | `b80a888c0e91b2a637d0dbb75c77e53085ced327` | `3791a568ac4960bd11c79ab2cc2bc6cc05e3b4d7bda1b98b6c33b807e1c4f9ca` |
