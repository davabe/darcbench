# Cache capacity across an allowed CPU set

15 December 2026 · memory.bandwidth 3.1.1 and 3.1.2

## Question and decision

Could a working set clear the two-times-LLC check on the first eligible
CPU and still be small relative to the caches accessible to multiple
workers? Yes. Four disjoint reported LLCs of 16 MiB each provide a
counterexample. A 64 MiB aggregate clears a 32 MiB threshold. Four
workers on those domains could require a 128 MiB threshold under the
same rule.

Keep the timed kernels and sizing policy unchanged. Add an independent
[placement check](../BENCHMARK-METHODOLOGY.md#memory), preserve the sizes
and degrade the result when the check fails or coverage is incomplete.
Use the [Linux cache ABI](https://github.com/torvalds/linux/blob/v6.8/Documentation/ABI/testing/sysfs-devices-system-cpu)
for cache level, type, size and sharing lists. Only data and unified
caches participate. CPU numbers establish sharing within this observation.
The comparison facts use a histogram of domain properties.

## Read-only inventory experiment

For a two-socket example use two 45 MiB LLCs and 36 L2 caches
of 256 KiB, each L2 shared by two SMT siblings. Select only CPUs present
in the process mask. Inspect each CPU's cache entries and run the following
preview in a fresh process with the chosen affinity.

```sh
taskset -c "$cpus" darcbench doctor --json --profile quick --modules memory.bandwidth
```

These are read-only previews. No memory workload was started. The
full two-socket plan uses 180 MiB split into 72 slices.
The shared L2 allowance distinguishes siblings from two
workers with separate private caches.

| Eligible CPU selection | Workers | Simultaneous LLC, MiB | L2 allowance per worker, KiB | Multi slice, MiB |
|---|---:|---:|---:|---:|
| All | 72 | 90 | 128 | 2.5 |
| SMT siblings | 2 | 45 | 128 | 90 |
| Distinct cores in one LLC | 2 | 45 | 256 | 90 |
| One core in each LLC | 2 | 90 | 256 | 90 |
| Four sibling pairs across LLCs | 8 | 90 | 128 | 22.5 |
| One logical CPU | 1 | 45 | 256 | 180 |

The preview used the debug build from tree
`f85a6834e47064be69a7905e87371ab88676290e`, SHA-256
`32ef83c7e1d1aed2d6bda883b1e9d31794111c5d86ab74fb50ccfb6ed617ec94`.

## Controlled topology experiment

Use two freshly booted offline QEMU x86-64 guests, one for each build.
Use Linux 6.8.0-155-generic, TCG with `-cpu max`, 6 GiB RAM,
`-smp 4,sockets=4,cores=1,threads=1` and `-nic none`. Check sysfs for
four distinct 16 MiB L3s and four 512 KiB L2s. Give the test cgroup
2 GiB without swap. Run as an unprivileged user with a separate home
per case. Apply each process affinity before both preview and run.
The initial guest quota is 400,000 / 100,000 µs. The last case reduces
it to 200,000 / 100,000 µs with all four CPUs allowed.

```sh
darcbench doctor --profile quick --modules memory.bandwidth --json
darcbench run --profile quick --modules memory.bandwidth --no-tui
darcbench verify "$run/bundle.json" --events "$run/events.ndjson" --json
```

Here `run` is the output directory for that invocation. Compare the saved
plan fields, the signed cache facts, the preview and every observation.
Before running, predict the new warning only for the first row. Run the
cases once in the order shown for A, then once in that order for B.
Retain all attempts, including high-variance results.

| CPUs allowed | Workers | Multi slice, MiB | Concurrent LLC, MiB | B cache flag | Random read multi CV, A → B | Guest wall seconds, A → B |
|---|---:|---:|---:|---|---|---|
| 0–3 | 4 | 16 | 64 | Small | 39.62% → 2.55% | 52.576 → 51.389 |
| 0–1 | 2 | 32 | 32 | Clear | 0.54% → 3.17% | 54.130 → 54.000 |
| 0 | 1 | 64 | 16 | Clear | 2.22% → 3.48% | 55.691 → 53.725 |
| 0–3 with quota | 2 | 32 | 32 | Clear | 18.81% → 64.98% | 92.598 → 51.845 |

All eight plans used a 64 MiB aggregate, 64 MiB single buffer, 256 KiB
cache buffer and 192 MiB estimated peak kernel allocation. All plan fields
except the live allocation budget were unchanged within each pair. The
earlier single-domain flag stayed clear for all eight results. B's new
check flagged the predicted row, even though measured dispersion there
was lower. Both builds degraded that case for different reasons. Both
also degraded the last case for high random-read variance. The remaining
four attempts completed without warnings.

The 3.1.2 cache facts matched the per-run preview and the signed
comparison record. All eight signatures, scores, evidence records and
logs verified. Each result has 13 metrics with one warm-up and five
measured repetitions each, 520 measured observations across the study.
There is one observation of each run configuration per build. The large CV
increase under quota and wall time differences cannot identify a cause or
estimate repeatability. Emulated cache descriptions test the decision
logic. They provide no evidence of cache residency, physical DRAM speed,
NUMA placement or a change in engine performance.

| Build | Git tree | x86-64 musl SHA-256 |
|---|---|---|
| A · 3.1.1 | `f472e3e46d6b4d3e7e33652936401bbab9d795d3` | `2d551d4772ac3b0c825c5606e1f0785888d26c7ff6662d28bedee3638b89bac1` |
| B · 3.1.2 | `82c430d1faea6d96a9faff0682996e2789334f04` | `ad2c8fc64ad45fad404e7f3d9155ad3ff1a15f5a159586b04da1bc711fae807f` |
