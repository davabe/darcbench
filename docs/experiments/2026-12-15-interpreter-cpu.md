# Residual CPU during PHP and Node workloads

15 December 2026 · Linux x86-64 · Isolated guest controls

## Decision

Keep live interpreter accounting and split the CPU denominators. The
first change alone missed both positive controls. The combined change
detected all four sustained 14% controls with the existing warning rule
and produced no load warnings in the twelve lower-load runs. The machine
busy share, all thresholds, score arithmetic and measured operations stay
fixed. A better estimate can still change a verdict or a module warning.
This is a check of accounting in emulation. Physical-host accuracy,
attribution of kernel work and tenant identity remain open.

## Counter model

A consuming wait transfers a child's CPU into the parent's cumulative
[child time fields](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html).
Differencing the parent alone misses CPU during the invocation and can
subtract the entire invocation on its exit. The new
[observer](../../crates/darcbench-inventory/src/telemetry/interpreter.rs)
includes the live direct child. It checks the parent, PID and generation
and retries one transition. The supervisor announces handover before a
consuming wait. A gap invalidates the adjacent process deltas. The
machine counters remain usable when only a process endpoint is missing.

The machine and process counters both use USER_HZ. Yet the aggregate
tick count can differ from elapsed capacity, while Linux may adjust
reported process times to scheduler runtime. Check the Linux 6.8 sources
for [machine accounting](https://github.com/torvalds/linux/blob/v6.8/fs/proc/stat.c#L93-L129),
[process time](https://github.com/torvalds/linux/blob/v6.8/fs/proc/array.c#L541-L575)
and [scheduler adjustment](https://github.com/torvalds/linux/blob/v6.8/kernel/sched/cputime.c#L501-L529).
Neither counter supplies a known physical utilization in a virtual machine.

A deterministic test uses 90 busy ticks of 150 machine ticks and 106
process ticks over one second on two CPUs at 100 ticks/s. Common
normalization gives zero after clamping. The [separate denominators](../BENCHMARK-METHODOLOGY.md#residual-cpu)
give 60 − 53 = 7 percentage points. The implementation performs the
subtraction before floating-point rounding to preserve exact threshold
crossings. Each available new interval records the eight replay inputs.
The offline verifier independently computes the share in seconds.

## Design

All binaries used Rust 1.97.1 and the static x86-64 musl build. The
revision IDs below identify the Git trees of the tested builds.
Successive builds include adjacent verification
changes. No speed comparison of their workloads is implied.

| Arm | Git tree | Interpreter CPU and denominator |
|---|---|---|
| A | `7d982fa5e0609d7ccd2999d6c306de85aa87a910` | Reaped children, machine ticks |
| B | `a085e10b8107277bf9df17845fd3ce2c7328d3a6` | Live and reaped children, machine ticks |
| C | `de8cd81708adb2259084d00bea166636bdd9f56e` | Live and reaped children, elapsed processor capacity |

For B, use the committed tree
`ba7b9c93c1ccc2d87b264eb930500415f970c8ff`. The original development
tree differs only in `scripts/e2e.sh` and may be absent in a fresh
clone. A rebuild produced the same executable bytes. The static
executable SHA-256 identifiers in A, B, C order are

```text
0035c5c4632e82d5036295ff8bb6e1922e29445a303f289523ed8775e912ba40
a09dffb3a18fc4cb17c0653e0beaea70b05ba14400a6a535b3e1fc0042e983a9
459471aa9c9e6b68446632edfa04dd2cf353373ea566d03fd6e7a7d3938fffc3
```

Each trial starts a fresh QEMU TCG guest with two virtual CPUs, 6 GiB
RAM, Linux 6.8.0-155-generic and loopback only. Run PHP 8.3.6 and Node
24.20.0 serially with separate private homes, UID 1000, no capabilities
and no privilege gain. Limit their cgroup v2 subtree to 1 GiB with
swap disabled. Leave `cpu.max` unlimited. The A modules are
`php.runtime@2.0.0` and `node.runtime@3.0.0`. B and C use patches
2.0.1 and 3.0.1 respectively. Use Quick custom subsets and require
successful preflight for each invocation.

For the positive controls use a separate sibling cgroup in the guest,
64 MiB memory, swap disabled and 14,000 or 28,000 µs CPU per 100,000 µs.
Run a bounded single Python worker there before preflight and during
both runs. It repeats 2,000 integer updates
`x = (137 * x + 11) % 1009` between stop checks, with an independent
880-second deadline. Record cgroup counters around each agent process.
The reference is `100 × Δusage_usec / (2 × wall_usec)` for the sibling.
It shares kernel accounting with the agent. This separate workload
checks sensitivity. Other activity can also contribute to the estimate.

| Added worker | Guest CPU affinity on host | Build order | First runtime per guest |
|---|---|---|---|
| None | 30–31 | ABBA BAAB CCCC | PNNP PNNP PNNP |
| 7% nominal | 34–35 | ABBA CC | PNPN NP |
| 14% nominal | 24–25 | BCCB | PNPN |

P means PHP first and N means Node first. The C follow-ups at zero
and 7% were specified after B missed the positive control. Only the
14% control interleaves B and C. The three follow-up groups could
overlap on the host, with other development activity. They do not
supply randomized or independent population samples. Two initial
7% guest setup attempts failed before sampling, one at cgroup setup
and one at the readiness deadline. Keep the logs of both failures.

## Observations

Each cell gives a range across runs or a single repeated value. Use
each run's median of the available residual percentages. Peak and
longest streak are maxima over the runs in a row. A streak counts
observations at or above 10%. A missing observation holds the count.

| Worker | Runtime | Build | Runs | Median (%) | Peak (%) | Longest streak |
|---|---|---|---:|---:|---:|---:|
| None | PHP | A | 4 | 0 | 25.67 | 1 |
| None | PHP | B | 4 | 0 | 0 | 0 |
| None | PHP | C | 4 | 0.89–1.15 | 7.79 | 0 |
| None | Node | A | 4 | 0 | 73.49 | 2 |
| None | Node | B | 4 | 0 | 0 | 0 |
| None | Node | C | 4 | 0.56–0.93 | 13.26 | 2 |
| 7% | PHP | A | 2 | 2.24–2.76 | 30.39 | 2 |
| 7% | PHP | B | 2 | 0.56–1.11 | 4.84 | 0 |
| 7% | PHP | C | 2 | 6.85–7.34 | 17.03 | 3 |
| 7% | Node | A | 2 | 0–1.71 | 77.30 | 2 |
| 7% | Node | B | 2 | 0 | 2.75 | 0 |
| 7% | Node | C | 2 | 6.59–6.84 | 10.42 | 1 |
| 14% | PHP | B | 2 | 6.21–6.23 | 9.34 | 0 |
| 14% | PHP | C | 2 | 12.95–13.45 | 16.47 | 41 |
| 14% | Node | B | 2 | 4.64–5.14 | 8.89 | 0 |
| 14% | Node | C | 2 | 13.03–13.09 | 17.69 | 99 |

In four adjacent pairs without the worker, the median change in
peak from A to B was −23.45 percentage points for PHP (range −25.67 to
−17.11) and −66.69 for Node (−73.49 to −60.92). No A run reached the
20-observation warning threshold. B gave zero on all 750 observations
without the worker. The metered sibling exposed the cost of this result.
At 6.97–7.00% measured load, B still returned zero on 202 of 235 Node
intervals. At 13.93–14.00% measured load B never even crossed 10%.

### Diagnostic replay

Before running C, instrument B on two separate boots, Node first,
one with the 7% worker and one without. These four diagnostic runs
are additional to the 44 above. The instrumented binary had SHA-256
`89e3c53d32fa8c48de1899596deb0b8301228cebbaf9de2c92964541ce0a13b2`.
Read monotonic microseconds around the combined machine and process
reads and use the midpoint difference. C narrows the bracket to the
process read. The auxiliary trace reproduced B's signed residuals to
within 5 × 10⁻¹⁶ percentage points. Replay both formulas on the same
intervals before testing C in the agent.

| Worker | Runtime | Intervals | Mean machine ticks / elapsed capacity | B median (%) | Revised median (%) |
|---|---|---:|---:|---:|---:|
| None | PHP | 69 | 0.917 | 0 | 1.119 |
| None | Node | 115 | 0.894 | 0 | 0.637 |
| 7% | PHP | 69 | 0.892 | 1.111 | 7.099 |
| 7% | Node | 126 | 0.861 | 0 | 7.025 |

### Follow-up and costs

Before C, require each 7% control median to be within two percentage
points of its metered sibling and no sustained load warning in the
lower-load groups. The largest error was 0.42 points. In the higher
control the largest error was 1.04 points. The two adjacent C minus B
differences in run medians ranged from +6.72 to +7.24 points for PHP
and +7.89 to +8.45 for Node. All four C runs crossed the warning
threshold and retained their metrics. None triggered the 300-reading
stop rule. Runs this short cannot assess that rule. The ranges describe
these pairs only. They give no population confidence bound.

C also returned more residual activity than B with no deliberate peer.
A single reading would be a poor alarm. C supplied 1,421 of 1,425
residuals. Two adjacent readings were missing for PHP in launch 09
and two for Node in launch 12. The signed guard disclosures reflect the
gaps. Independent replay agreed within 2 × 10⁻¹⁴ percentage points.

Across the 48 runs, verification passed for signatures, scores, evidence
and event replay. All retained seven metrics. Of 15 degraded modules,
11 had variance warnings and four had load warnings. Keep all 4,376
observations including the gaps. Recorded durations were 58.525–128.071 s.
Peak child RSS from the launcher was 16,776–59,648 KiB and includes
preflight in the child high-water mark. Guest steal was zero. No guest
temperature was available. The scheduler and time source are shared
limitations of the sibling check.

## Repeat the audit

In each disposable guest, set a fresh `DARCBENCH_HOME` per runtime.
For each module in the specified order run `doctor` then `run`, both
with `--profile quick --modules "$module" --json`. Stop on preflight
failure. Preserve the original `bundle.json`, `events.ndjson` and a
launcher `resources.json` per `TRIAL/{php,node}/` directory. The
launcher records `doctor` as JSON, monotonic `wall` in seconds around
the run, exit `code` and `maxrss_kib`. Under `pre` and `post` keep
the raw `memory.max`, `memory.peak`, `memory.events`, `cpu.max` and
`cpu.stat` text. Add `peer.cpu.max`, `peer.cpu.stat` and
`peer.memory.events` for the sibling.

Only for the diagnostic build, add `study_hz` from `_SC_CLK_TCK` and
`study` as an array of lines, starting with the baseline. Each line is
`STUDY pre_us post_us cpus total_ticks busy_ticks process_ticks group_usage_delta_us group_elapsed_delta_us busy_pct residual_pct`.
The three tick counters are cumulative. The launcher data is unsigned.

Use distinct trial names and a trusted local verifier. The study
[script](../../scripts/study-interpreter-cpu.py) rejects duplicate runs,
missing controls and irreproducible counters. Keep its output private.

```sh
python3 -I scripts/study-interpreter-cpu.py --verify-with "$BIN" \
    "$PRIVATE"/x86-residual-* "$PRIVATE"/x86-peer-* \
    "$PRIVATE"/x86-counters-* "$PRIVATE"/x86-probe14-* > "$PRIVATE"/audit.json
```
