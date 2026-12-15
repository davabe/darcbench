# Agent admission, interrupts and historical replay

15 December 2026 · Functional experiments under Linux

## Scope and reproduction

All workload executions below
used separate ephemeral x86-64 QEMU TCG guests with two virtual CPUs,
6 GiB of memory, Linux 6.8.0-155, no disk devices, no host shares and no
external network interface. The init process prepared test mounts and
limits. The agent ran as UID 1000 with no elevated capabilities. Guests
had no swap. The private lab retains serial logs, init programs, binary
hashes, signed bundles and raw event streams. No operator keys or raw
inventories are included here.

Use Rust 1.97.1 and the x86-64 musl target with the locked workspace.
Compare each command in a fresh guest. For every reported artifact run
`darcbench verify bundle.json --events events.ndjson --json`. An invalid
interrupted result is expected to return 3 even if the signature, score
and event checks agree. These checks exercise state transitions. Neither
guest timings nor device figures characterize the physical server.

## Historical CPU evidence

Build merge `b9037c1c55df43dee1570a84f4ab5c01620d12e8` and run the following
commands in an empty guest after its original `doctor` passes.

```sh
darcbench run --profile quick --modules cpu.mixed --json
darcbench run --profile read-only --json
```

The old agent verified both results. The verifier from tree
`363a3d38f627aeb42604d6f7a6ce117e40f0d751` verified both signatures but
rejected the first CPU series in each. In CPU 1.1.0 before `5ae5b89`
the warm-up and measured repetitions shared one counter, while outlier
indices addressed just the measured slice. The later producer reset the
counter and indexed the whole stored vector. Both layouts share a version.

A verifier now chooses a single layout from the first measured CPU sample,
only for CPU 1.1.0 with no separate workload profile. It checks every
repetition and index under that layout, including the second adaptive
batch. The signed records are unchanged. A mixed convention, a late reset,
or continuous numbering on the current version fails regression tests.

| Original run | Metrics | Samples including warm-ups | Outliers | Events | Recheck |
|---|---:|---:|---:|---:|---|
| Custom CPU | 10 | 60 | 5 | 85 | Passed |
| Read-only CPU and RAM | 23 | 138 | 14 | 222 | Passed |

The missing comparison records stay missing. The old RAM version has
partial contract coverage. Historical event logs lack full telemetry
reconstruction. The current validator still reports those limitations.

## State and cancellation

For `doctor --modules cpu.mixed --json`, point `--home` to dedicated
fixtures in the guest. Compare the earlier preflight and `aa7de00`.
Check directory entries before and after the command. A missing directory
and a directory with a private, valid 32-byte seed both passed. The home
itself, a nonwritable directory and a directory containing unrelated data
were refused. Three previously admitted cases now fail before execution.

| Fixture | Blocking check |
|---|---|
| 31-byte signing key | `state.directory` |
| 32-byte key readable by other users | `state.directory` |
| Separate 1 MiB results mount | `storage.results_space` |

With a fresh private state per command, deliver SIGINT during a CPU run,
SIGTERM during a storage run and SIGTERM during a dashboard run with an
active event subscriber. The CLI exits were 130. The dashboard closed its
stream and exited normally. Close the CLI progress pipe at the start and
again during a module. An earlier release build aborted on a broken pipe
and left no bundle in the first case. After `795c5eb` both pipe closures
returned 1. All five cases saved a signed invalid cancellation and passed
offline consistency checks. The [integration script](../../scripts/e2e.sh)
exercises signal delivery and pipe closure.

## Cgroup discovery and changing CPU allocations

For v1 mount memory and the combined CPU and CPU accounting controllers
outside `/sys/fs/cgroup`. For v2 mount the unified hierarchy at a path
containing a space. Compare the root, a child inheriting its parent's
limits and a leaf with stricter limits. The probe was
`doctor --profile quick --modules php.runtime --json`, with 128 MiB
estimated memory demand. No PHP workload was started.

| Visible limit | Prior v1 and v2 | With hierarchy discovery |
|---|---|---|
| Root, no finite CPU limit | Admitted | Admitted |
| Ancestor 96 MiB, 0.5 CPU | Admitted, CPU absent | Blocked, 0.5 CPU |
| Leaf 64 MiB, 0.25 CPU | Admitted, CPU absent | Blocked, 0.25 CPU |
| Unreadable v2 memory limit | Admitted without a gap | Blocked, inventory gap |

The checks cover the [v2 hierarchy](https://docs.kernel.org/admin-guide/cgroup-v2.html),
[legacy memory controller](https://docs.kernel.org/admin-guide/cgroup-v1/memory.html),
[CPU quotas](https://docs.kernel.org/scheduler/sched-bwc.html) and
[per-process mount metadata](https://man7.org/linux/man-pages/man5/proc_pid_mountinfo.5.html).
Ancestor limits hidden by a namespace remain unobservable. Quota and
affinity are separate from the worker count an application can use.

For live changes use a custom two-minute Endurance run with only
`cpu.mixed`. After the first start event wait two seconds, then change
one input inside the guest. Check the stop reason and signed cycle counts.
The previous agent completed nine cycles across a reduction from two
CPUs to one, changing worker counts and reporting 92.1% retention.
With `2c91e95`, the run stopped. Switching the allowed CPU from 0 to 1
under a 0.75 CPU quota also stopped the run despite equal mask sizes.

A different case began with a readable unlimited quota. Deny access to
`cpu.max` and reduce the quota to one CPU. The earlier agent completed
six passes with two workers, 535 events and 93.8% retention. A read error
and no visible ceiling had the same representation. Distinguishing those
states stopped the new run before a full pass, 2.08 s after requesting the
change. Its 34 events verified and it reported no retention. This one
elapsed interval includes the change request and shutdown, and establishes
no response-time bound. A limit change entirely between samples can escape
observation.

A separate pair of two-minute previews in **each** cgroup version denied
read access only to an ancestor's CPU quota. Both agents recorded the gap.
The revised one refused Endurance on `environment.cgroup_cpu` and still
allowed the one-pass Quick subset with a warning. The original one admitted
both. Use the short duration in this check. A 60-minute preview can also
hit the memory ceiling, obscuring the cause of the refusal.

## Admission before opening a cycle

Run `--profile endurance --duration-minutes 2 --modules memory.bandwidth,cpu.mixed`
under two CPUs and a 1 GiB cgroup. After the first CPU phase starts,
reduce memory to 512 MiB, only when current usage is below 128 MiB.
The frozen RAM workload requires 192 MiB, more than a quarter of the new
limit even with no other allocations. The old check admitted the next cycle
under the aggregate 60% limit. It then recorded a failed RAM attempt and an
empty second telemetry window. The new check stopped before opening that
window. Both signed cancellations verified, with 220 and 219 events
respectively. The test suite separately exercises 120 MiB of RAM work
against 256 MiB live availability with an earlier storage workload in
the plan. This avoids doing unnecessary I/O in a known unaffordable cycle.

## Evidence on separate filesystems

The [memory replay study](2026-12-15-endurance-memory.md) used the
original check for retained data. Test a separate results mount under
a one-CPU, 256 MiB cgroup. Compare the same CPU-only Endurance previews
with a tmpfs and an ext4 filesystem. The latter was a regular file on
the guest's tmpfs attached solely to an isolated loop device. The agent
sees ext4 on this path. The setup tests mount classification and planning,
not physical memory or storage costs of a normal ext4 deployment.

| Target, minutes | Earlier estimate, both mounts | Revised ext4 | Revised tmpfs |
|---:|---:|---:|---:|
| 2 | 24.69 MiB | 24.69 MiB | 24.69 MiB |
| 120 | 114.38 MiB | 114.38 MiB | 141.83 MiB |
| 150 | 135.40 MiB | 135.40 MiB | 174.24 MiB, blocked |
| 180 | 156.57 MiB, blocked | 156.57 MiB, blocked | 206.87 MiB, blocked |

The 150-minute decision changed only on the memory-backed destination.
The original matrix of 45 previews retained all 22 admissions and 23
refusals. The original 128 to 48 MiB live reduction repeated with two
completed attempts and 166 events, followed by a signed cancellation.

At 511 completed passes the unit fixture holds a 40 MiB log with 34 MiB
live headroom, 1 GiB initially and 5 GiB of filesystem space. An additional
CPU pass alone fits. The log by itself would exceed live memory on tmpfs.
The new check refuses that pass. Immediately before writing artifacts a
separate check uses the actual formatted JSON length, HTML length and
recorded event bytes plus 1 MiB for terminal events and overhead. It keeps
the filesystem reserve and checks headroom on memory-backed or unknown
destinations. A failure follows the signed failed-save path. The log stays
in process memory, which cannot offer durable recovery after the process
exits. External allocation or mount changes can still race the checks.

## Storage rounding at the boundary

Use the same temporary medium for scratch in a fresh guest. Leave
3,053,453,312 bytes (2,912 MiB) available using a temporary padding file.
Preflight selected exactly 364 MiB, one eighth of the free space. Creating
the per-run directory consumed part of that margin. The open-file check
rejected the fixture before fill and the run produced zero metrics. Its
signed failed result and 11 events verified correctly.

Allow 1 MiB for directory metadata before passing the free-space budget
to the workload. Keep the same final descriptor checks against the actual
space, one-eighth limit and 2 GiB minimum reserve. The same preflight and
run now agreed on 363 MiB. The run took 23.73 s in the module, emitted ten
metrics, wrote 483,397,632 logical bytes against the 5,413,797,888-byte
ceiling, and released the fixture. Free space returned to its initial
value. The run remained degraded for high variance in QD16 random writes
and mean data-sync latency. All 89 events verified. The selected size
already participates in the comparison fingerprint.

## Debug integration tests under emulation

The original full debug suite timed out in
`a_cycling_run_repeats_its_modules_and_measures_what_it_retained`.
A repeat of the same suite passed, so investigate schedule sensitivity
with the isolated real test. The watchdog requested cancellation at
about 240 s in a failing replay. The process remained active and retained
samples near the deadline. Cleanup and test overhead continued after the
request. It would be incorrect to diagnose a stalled workload from that
timeout alone.

Use `aa7de00e5cfc3b1085ff8ca036d358c95a1f2740`, build the Rust test
executable with `cargo test -p darcbench-agent --locked --no-run` and
strip its debug symbols for transport. For B add
`--config profile.test.package.darcbench-core.opt-level=3` when building.
Run only the test named above with one test thread in each new guest.
A and B used identical guest setup and the same unmodified four-minute
watchdog. The first pair was exploratory. Reverse the order in the next
two pairs and return to the original order for the fourth.

| Pair | Order | Original test profile, seconds | Optimized core in tests, seconds |
|---:|---|---:|---:|
| 1 | AB | 273.19, cancelled | 144.28, passed |
| 2 | BA | 272.65, cancelled | 157.63, passed |
| 3 | BA | 268.09, cancelled | 165.30, passed |
| 4 | AB | 263.15, passed | 143.68, passed |

The Rust harness measures setup, execution and cleanup. Its wall time can
exceed the workload limit even in a passing run. Cancelled trials are
censored. This experiment establishes a change in test completion on this
emulator, with little precision about the failure probability. It cannot
estimate a workload speedup. Keep the package override limited to the test
profile. Debug assertions, overflow checks, workload settings, production
profiles and safety limits are unchanged.

## Export, restoration and supervised startup

Compare trees `f800f5f82e1aafdcab021e5b0e649bad528ede1f` and
`1152f3e4c5dc84e5924758d4c39392a7977ac317` using the static Linux x86-64
agent. Start with two fresh state directories per guest. Require a passing
`doctor --profile quick --modules cpu.mixed --json` before each invocation.
Use the same options on `run`. For the first directory request an export to
`$DARCBENCH_HOME/export.json`. In the other directory, request two distinct
exports outside managed state. Check each successful export against stdout
and verify each committed bundle against its event log. Touch the earlier
bundle and compare the default diagnostic report ID to the later signed run.

| Observation | Earlier | Revised |
|---|---|---|
| In-state export | Created in 14.233 s | Refused in 0.042 s, zero runs |
| Subsequent status on that directory | Exit 1 | Exit 0 |
| External exports | Both matched | Both matched |
| Restored older file selected | Yes | No |
| Configured token in human startup output | Yes | No |
| Configured token in JSON startup output | Yes | No |

The credential check started a fresh loopback service in each output
mode with a random disposable 32-byte secret encoded as hex in
`DARCBENCH_TOKEN`. Capture both streams, wait for startup, signal a clean
stop, then record only the presence or absence of the secret. Neither
version wrote the value to stderr. The integration suite also exercises
a private credential file and a live authenticated request. It reads
the complete unbuffered output so a second line cannot escape inspection.

All five committed runs retained ten signed CPU metrics each. The earlier
in-state copy exposed a state-layout problem even though the measurement
completed. The revised refusal precedes execution. These are functional
observations from one pair of guests, with no throughput inference.

## Visibility of TCP listeners

A zero count can mean a successful empty survey, or it can follow a failed
read. To test admission independently of the number of open sockets, use
the same offline guest class with a private chroot. Present the guest's
procfs, sysfs, tmpfs and cgroup2 mounts and replace only the two TCP
tables inside the chroot. Run `inspect --json` and
`doctor --profile quick --modules cpu.mixed --json` as UID 1000 with no
capabilities. No workload or external connection is needed.

An initial attempt omitted the cgroup submount when preparing the chroot.
The memory guard refused all twelve cases. Keep that observation separate.
The comparisons below use the visible cgroup mount, a 512 MiB limit and
no swap. The guest lacks a CPU temperature reading in both builds. Compare
x86-64 musl binaries with SHA-256
`5ec2ef695fd00508fa606d02fbe8b3e2a0ea1abe34ab1ad366edd4d95e042986`
and `3b44f24306b34e980c5d5bb0b77a2908aa00e6a942ee6a05dfeead82c3239d82`.

Use the real kernel header for each family, one numbered row per synthetic
socket, zero-padded hexadecimal addresses and ports, and state 0A for a
listener. A denied file has mode 000. The two valid control tables in the
fourth case share port 8080 and include an established connection on 443.

| Inputs | Earlier doctor | Revised doctor | Revised listeners | Incomplete coverage |
| --- | --- | --- | --- | --- |
| Both headers only | Pass | Pass | None | No |
| IPv4 port 80 | Review | Review | 80 | No |
| IPv6 port 443 | Review | Review | 443 | No |
| Both families, non-web listeners | Pass | Pass | 22, 8080 | No |
| IPv4 denied, IPv6 port 8080 | Pass | Review | 8080 | Yes |
| IPv6 denied, IPv4 port 22 | Pass | Review | 22 | Yes |
| Both denied | Pass | Review | None | Yes |
| Blank IPv4 file, IPv6 port 443 | Review | Review | 443 | Yes |
| Port 22 followed by a truncated row | Pass | Review | 22 | Yes |
| Malformed IPv4 address, IPv6 port 22 | Pass | Review | 22 | Yes |
| Broken IPv4 row, IPv6 port 80 | Review | Review | 80 | Yes |
| Unknown IPv4 header above a port 443 row | Review | Review | None | Yes |

Review means exit 2 without acknowledgement. The earlier collector reported
a gap for valid empty tables, missed seven of eight incomplete surveys and
invented port 144 from the malformed address. The revised reader flagged
all eight and preserved listeners on every other readable row with a
recognized header. Incomplete evidence now
raises `system.listener_coverage`. Observed production listeners can also
raise `system.production`. These crafted cases exercise the decision rule.
They cannot estimate the false alarm rate on deployed hosts.
