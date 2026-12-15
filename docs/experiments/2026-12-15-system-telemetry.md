# System telemetry and memory headroom under a parent limit

## Question

Can the agent distinguish an unavailable reading from a measured zero, report
the binding memory ceiling, and preserve CPU evidence? The test concerns
measurement fidelity. The emulator cannot establish native overhead, DRAM
bandwidth or platform rankings.

Both revisions use the pinned Rust toolchain and the release x86_64 musl agent.

| Build | Source commit | Binary SHA-256 |
| --- | --- | --- |
| A | `135f7a2fd1205d305149dd8e28ed16f5f91e5fdb` | `101ef412f509c8be1a01f1f5facb52a8f6354819086d79798d994302369d41d2` |
| B | `0efbc797245a8e6d1406732127e8bca19e469ebc` | `c5a18be685a81e2c5779044ce6db1d9f4c56321f8a227a6c802a0fa40de5638d` |

## Controlled procfs inputs

In a disposable offline guest, a separate probe linked against each inventory
library serialized one fresh `TelemetrySampler::new().sample()` per process.
Bind mounts over the guest's loadavg and meminfo supplied the following nine
fixtures. Each boot also read the genuine guest files. Never overlay host
procfs. The normal fixture used a load of 1.25, total and available memory of
128 and 96 KiB and total and free swap of 64 and 16 KiB.

| Input | A observed | B available fields |
| --- | --- | --- |
| Normal | 1.25, 32 KiB used, 48 KiB swap used | All three, unchanged |
| Load 0, all memory available, no swap | Three zeros | All three, unchanged |
| Empty files | Three zeros | None |
| Invalid load, only totals present | 0, 128 KiB, 64 KiB | None |
| Negative load, available and free above totals | −1, 0, 0 | None |
| NaN, MB instead of kB, missing swap unit | null, 128 KiB, 64 KiB | None |
| Duplicate available memory and swap total | 1.25, 112 KiB, 112 KiB | Load only |
| Infinite load, swap only | null, 0, 48 KiB | Swap only |
| Valid load and memory only | 1.25, 32 KiB, 0 | Load and memory |

The new flags describe numeric fields independently. Older signed streams
lack these flags. Their original zero values are ambiguous. Summary coverage
counts exclude unreadable readings. Views must consult availability even
when a compatibility field contains a numeric zero.

## Operator check

Use an offline x86_64 Linux 6.8.0-155-generic guest under multi-threaded QEMU
TCG, CPU max, 2 vCPUs, 6144 MiB, tmpfs, loopback only. Enable the memory
controller in a fresh cgroup v2 tree. Set the parent's memory.max to 268435456
and memory.swap.max to zero, the leaf's memory.max to 536870912. Run inside
the leaf as UID 1000 with no capabilities. Compare inventory, doctor, the
signed environment and the report. The visible machine total was 6,212,702,208
bytes. Both builds detected the 256 MiB effective ceiling. A highlighted only
5.8 GiB in the human summary. B also showed the ceiling and current remaining
allowance. Independent captures returned 257,417,216 and 255,827,968 bytes.
Headroom is a snapshot that can change between commands and is shared with
other descendants. It cannot guarantee an allocation.

An initial harness attempt assumed the wrong JSON envelope for inspect. It
was retained and corrected before the comparison. Both individual runs
completed with ten metrics and 13 ticks. Signed durations were 13.724 and
14.253 s. Multi-worker DEFLATE CV rose from 3.978% to 18.883%. This prompted
the paired investigation below.

## Replication and uncertainty

On a fresh guest, run `doctor` then `run` with
`--profile quick --modules cpu.mixed --json`, a fresh `DARCBENCH_HOME`
per run, 150 s subprocess timeouts and one second after each verification.
Require preflight success, save the complete bundle and NDJSON, then run
`verify bundle.json --events events.ndjson --json`. Retain the command
timings and differences in child user and system CPU time across run. The
emulator was restricted to host CPUs 32 and 33. Other builds and guests
were active on the host. There was no dedicated physical CPU reservation.

The first sequence was `ABBA BAAB BAAB ABBA`. A second boot repeated it with
labels swapped, `BAAB ABBA ABBA BAAB`, following wide dispersion in the
first eight pairs. Each adjacent pair contributes one B minus A difference
in percentage points for CV or 100 × (B/A − 1) for positive quantities.
Each run contributed five measured repetitions for each of ten rates.
The equal-weight geometric mean is a diagnostic across ten within-pair
rate ratios. It has no effect on scoring.

| Quantity | Median A | Median B | Median paired change | 4th to 13th ordered change | Full change range |
| --- | ---: | ---: | ---: | ---: | ---: |
| Signed duration (s) | 12.828 | 12.957 | +1.35% | −0.72 to +3.11% | −4.95 to +6.64% |
| Child CPU (s) | 18.272 | 18.784 | +0.93% | −0.41 to +3.07% | −5.06 to +7.45% |
| DEFLATE multi CV | 3.55% | 2.63% | −1.26 pp | −3.88 to +4.87 pp | −19.83 to +21.70 pp |
| Median of ten CVs | 3.20% | 2.51% | −0.71 pp | −1.19 to +0.19 pp | −3.56 to +5.25 pp |
| DEFLATE multi rate | 6.177 | 6.263 | +0.11% | −1.68 to +3.33% | −4.11 to +15.17% |
| Geometric mean of ratios | — | — | +0.23% | −3.59 to +1.80% | −4.20 to +6.19% |

All 32 runs completed and verified against their events. There were 193
telemetry ticks per build. B had full coverage on all three new channels.
The two DEFLATE CVs above 15% (21.11% A, 23.61% B) remain included.
The first and second blocks gave opposite directions for DEFLATE CV
(+1.45 and −2.87 pp). Duration changes also depend on order (AB −0.14%,
BA +2.06%).

For 16 independent continuous pairs with a common median the central order
bounds above would have 97.87% coverage by the binomial sign calculation.
The pairs shared boots, order was deterministic, and replication followed
inspection. Treat the ranges as descriptive. Keep the change for the
observable distinction between zero and missing data. A performance benefit,
a precise overhead bound and a stability improvement remain unproven. Repeat
on dedicated native hosts with randomized blocks before making such claims.
