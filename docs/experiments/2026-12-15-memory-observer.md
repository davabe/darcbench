# Random gathers, CPU placement and an observer under emulation

**Decision, 2026-12-15.** Keep a one-pass floor after calibration. A second
pass raised cost and failed to consistently improve repeatability. A low
within-trial MAD did not predict reproducibility across trials. Record the
placement of the observer as well as that of the measured process. Keep
completed observations from failed diagnostics out of the success CSV.

## Conditions

All 162 invocations used a private offline x86-64 Linux guest, QEMU 8.2.2
TCG with two vCPUs, 6,144 MiB, kernel 6.8.0-155-generic, loopback only,
unprivileged UID 1000. Each of the nine boots passed the agent's Quick
memory preflight for the chosen placement. No physical throughput, NUMA,
TLB, cache miss or DRAM conclusion follows. The host continued other builds
and guests. These tests do not qualify a calibration machine.

Rust 1.97.1, locked release build for `x86_64-unknown-linux-musl`,
`memory.bandwidth@3.1.1`. The first eight boots use source tree
`813ab9a82dbcdae377d8455ac1981ad8327e7419`. Binary SHA-256 values follow.

| Instrument | SHA-256 |
|---|---|
| Preflight | `dabeb7de9d049db4258cba7b89d7cd9b42c79d2877da15f5f64dc8920ca22547` |
| Original characterise | `5cb024505be5e25026cbe7ee99b25b6908d0c1294f78c9ea95edfe824d2af5fc` |
| Characterise with failure records | `cce65b566858a6c207539e70b21535b2c7ec1bf24a4ab466eee7eb3c04d28207` |

The [Linux diagnostic](../CHARACTERISATION-RUNBOOK.md#8-bounded-linux-memory-diagnostics)
used Quick, one child per invocation, ordinary worker lifetime, corpus seed
`982568536417328877`, one warm-up and five measured repetitions. Each rate
is the median of the five, in logical MiB/s. Relative MAD is 1.4826 times
MAD divided by the median. Within-trial results below are the median of
trial dispersions. Across-trial results use the trial medians within each
boot and condition. Ratios use adjacent pairs or complete triplets. Ranges
are observed extrema. Trials in a boot share an environment.

The 50 MiB/s boundary was chosen after an earlier exploratory set showed
two groups near 19 and 160. It counts recurrence in this experiment only.
Cooperative stop at 60 s, supervisor at 180 s. No retries or replacements.

## One and two passes

Each letter is one child. The schedule used `ABDC BCAD CDBA DACB` twice
for 64 MiB single-worker reads. A/B allowed either CPU, C/D only CPU 0.
A/C used a floor of one and B/D two. Then `XYYX YXXY YXXY XYYX` used two
workers with 32 MiB each, both CPUs permitted, X one and Y two. The
emulator was restricted to host CPUs 14–17. A Python observer inherited
each child mask and sampled its main thread's proc stat and scheduler
counters approximately every 100 ms.

Boot 1 stopped at zero-based index 20, a B deadline after 60.385 s. Boot
2 resumed at the first unstarted trial. Keep these cohorts separate.
The actual work counts equalled the floors.

| Boot | Cell | Complete | Below 50 | MiB/s | Within MAD % | Across MAD % | Wall s |
|---|---|---:|---:|---:|---:|---:|---:|
| 1 | A | 5/5 | 5 | 20.01 | 0.86 | 12.42 | 33.94 |
| 1 | B | 5/6 | 5 | 20.07 | 0.59 | 6.78 | 52.74 |
| 1 | C | 5/5 | 0 | 140.41 | 0.63 | 2.66 | 7.71 |
| 1 | D | 5/5 | 0 | 140.17 | 1.86 | 2.27 | 10.45 |
| 2 | A | 3/3 | 3 | 20.86 | 0.89 | 5.48 | 33.03 |
| 2 | B | 2/2 | 2 | 20.45 | 0.86 | unavailable | 53.72 |
| 2 | C | 3/3 | 0 | 143.94 | 1.63 | 3.08 | 7.56 |
| 2 | D | 3/3 | 0 | 142.46 | 0.52 | 1.03 | 10.30 |
| 2 | X | 8/8 | 0 | 315.10 | 2.50 | 2.66 | 5.07 |
| 2 | Y | 8/8 | 0 | 328.79 | 2.59 | 4.04 | 7.50 |

The eight Y/X ratios had median 1.032 and range 0.908–1.169. One X trial
changed by more than 2× between first and last measured duration. No Y
trial did. Across-trial dispersion rose and median wall time grew by 48%.
The single-worker results also depend strongly on placement. The failed B
can bias its completed-only estimates.

## Which process was pinned?

Two fresh boots on emulator CPUs 18–21 used guest CPU orders
`01 10 10 01 10 01 01 10` and its bitwise complement. The 32 children
used one pass, 64 MiB and the observer on the same vCPU. All exceeded 50.
The median CPU 1 / CPU 0 paired ratios were 0.997 [0.865, 1.108] and
0.996 [0.933, 1.304].

The next two boots on emulator CPUs 14–17 used `ABC BCA CAB CBA BAC ACB`
and its reverse, A allowing both CPUs, B CPU 0 and C CPU 1. All 12 A
trials were slow, including ten with zero observed scheduler migrations
between the first and last poll. None of the 24 B/C trials was slow.
The median A/B ratios were 0.158 and 0.155. A/C gave 0.152 and 0.161.
The observer inherited the same mask, confounding this contrast.

The last two placement boots used emulator CPUs 18–21, the same six
triplets and their reverse. The worker stayed on CPU 0 throughout one
boot, CPU 1 throughout the next. The observer ran on that CPU (A), on the
other CPU (B), or on the other CPU waiting for the output with no proc
polling (C). We checked the inherited worker mask after process creation.

| Worker | Observer | Below 50 | Median MiB/s [range] | Median involuntary switches |
|---|---|---:|---|---:|
| 0 | A | 0/6 | 144.57 [115.86, 157.70] | 200.5 |
| 0 | B | 6/6 | 23.69 [20.89, 26.03] | 45.5 |
| 0 | C | 5/6 | 24.14 [22.62, 177.79] | 40.5 |
| 1 | A | 0/6 | 151.90 [102.77, 161.68] | 196.5 |
| 1 | B | 5/6 | 21.85 [20.81, 183.90] | 49.5 |
| 1 | C | 6/6 | 23.31 [20.98, 26.68] | 47.5 |

| Paired contrast | CPU 0 median [range] | CPU 1 median [range] |
|---|---|---|
| A/B | 6.134 [4.801, 6.937] | 6.476 [0.815, 7.404] |
| A/C | 5.972 [0.887, 6.403] | 6.287 [4.163, 7.517] |
| B/C | 0.948 [0.146, 1.067] | 1.018 [0.831, 6.891] |

The two large observations in B or C remain in the table. Observer
placement changed the distribution in these boots. Even a pinned worker
can show both levels. The process counters alone cannot identify a
mechanism. No trial recorded a major page fault. The observer sampled
only the main thread and may have missed placement changes. Before
changing the workload, repeat with dedicated native hardware, independent
boots and an explicit observation policy.

## Retain failure evidence

The ninth boot used emulator CPUs 14–17, worker CPU 0, a waiting observer
on CPU 1 and two binary revisions. The new sources correspond to tree
`94f4261514fb8a5efbc52ae09e2fe3d90fe9b331`. The original and revised
diagnostic use the same kernels and time limits. The original binaries
are A and the revised ones B.

| Order and request | Original | Revised |
|---|---|---|
| ABBA, 64 MiB, floor 4 | 2 timeouts, no retained observations | 2 timeouts, each retained 2 probes, 1 warm-up and 3 measured repetitions |
| BAAB, 4 MiB, floor 1 | 2 successes, 6 CSV rows each | 2 successes, 6 CSV rows each |
| AB, multi-thread triad, 256 MiB per buffer | Refused | Refused with the request and the failed budget check |

All four timeouts exited 1 after 60.193–60.237 s including launch and
cleanup. CPU time was 60.136–60.188 s and peak child RSS 131,840 KiB.
The original error occupied 116 bytes. The two new records took 1,148 and
1,149 bytes. The four successes took 1.622–1.693 s with peak RSS 14,632
KiB. This sample cannot resolve small overheads. The triad needed
1,610,612,736 bytes, above the effective 25% budget. All six failures
returned only the CSV header. The earlier index 20 failure also survives
in the original files. Across all boots the arithmetic check covers 930
successful-trial observations including warm-ups and eight observations
retained from failed trials. None enters a score.

## Replay

```sh
python3 -I scripts/study-memory-observer.py "$PRIVATE_GATHER_DATA"
```

The local root has one directory per boot named in the script's
`BOOTS` table. Each contains `g<two-digit index><lowercase arm>/` children
with unmodified `samples.csv` and `stderr.txt`. `request.json` contains
`mask`, `metric` and `passes`. `resources.json` contains index, arm, mask,
observed CPU sequence (`cpus`), code, wall, user and sys seconds, maxrss_kib,
major and minor faults, involuntary switches and observed migrations.
The observer and trace boots also include observer CPU list and polls.
Each child had its own supervisor process for resource accounting. Preserve
the preflight JSON, VM logs and SHA-256 digests beside these inputs. This
is a descriptive replay of unsigned diagnostic files. The script rejects
missing children, wrong schedules, inconsistent timers or rates and
misnumbered phases.
