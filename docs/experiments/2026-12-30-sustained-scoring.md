# Cost of recomputing sustained scores

## Question

Can a reader compute the same score with fewer temporary allocations as
the number of cycles grows? The comparison used local optimized builds
from the same toolchain, with the earlier implementation at `1907151`.
Neither the benchmark kernels nor the model inputs changed.

## Equivalence

A complete cycle still contains every distinct module observed as completed
or degraded in any cycle. Duplicate entries cannot supply a missing module.
The implementation sorts and deduplicates borrowed `(cycle, module)` pairs.
It computes the complete set once for the score and the two retention
windows. Each series retains its original first eligible direction and
collects only the values needed for the opening and closing medians. The
final aggregation still follows the ordered full metric keys.

The tests include all 256 availability masks for two modules over four
sparse cycles, repeated attempts, contradictory directions and custom
keys on either side of the temporary buffer boundary. A private comparison
also ran the following checks.

- 2,500 generated series included reversed and shuffled input, missing
  attempts, duplicate cycles, non-finite readings and extreme values.
  Complete cycle sets, scoring cycles and retention matched exactly.
- 83 saved and synthetic examples across three supported versions produced
  249 identical combinations of scores and variation results.
- 19,500 additional generated cases covered 1,473,690 metric records.
  Both implementations emitted byte-identical score cards, variation
  and calculation traces. The independent [Python checker](../../scripts/check-score.py)
  also checked each case. The command-line archive reader and the
  [model corpus](../../corpus/2026-08/README.md) provide separate compatibility checks.

## Local timing

A single process per trial ran on one logical CPU. It decoded synthetic
repeated recordings before timing the calls and consumed every result.
The order of the builds was `ABBA BAAB BAAB ABBA`. Each observation
used one warm-up followed by `max(3, floor(12288 / cycles))` calls.
The table reports the median time per call for `score_run` across eight
observations per build, excluding input parsing and output formatting.

| Complete cycles | Previous | Candidate |
|---:|---:|---:|
| 8 | 17.1 µs | 7.0 µs |
| 256 | 430.1 µs | 138.0 µs |
| 1,024 | 1.82 ms | 0.56 ms |
| 4,608 | 12.90 ms | 4.09 ms |

These figures describe the local cost of scoring. They cannot establish
a faster measured CPU, a smaller end-to-end verification time on a different
host, or a change to the calibration status.

## Report diagnostics

Compare the implementation in `814fe69` with `f649d4b` on the same
synthetic cycle recordings. The report reader now groups borrowed module
and metric names, orders the final published keys and reuses working
storage for within-cycle screens. It computes band separation and rank
spread from the same sort. A single ordered scan counts the observations
in the scorer's windows, including series missing from either endpoint.

The serialized diagnostic lengths and digests matched for 83 saved and
synthetic inputs and 2,500 generated series. The latter included
non-finite values, missing measurements, repeated or out-of-order cycles,
shared module-name prefixes and sparse cycle numbers. This checks the
diagnostic projection independently of the scoring comparison above.

Time only `performance_diagnostics` with one warm-up followed by
`max(2, floor(4096 / cycles))` calls per observation. Use the same build
order and median as above. An exploratory run overlapped other builds.
The table uses the repeat without concurrent compilation.

| Cycles | Previous | Candidate | Pairs with lower time |
|---:|---:|---:|---:|
| 8 | 219 µs | 207 µs | 8 of 8 |
| 256 | 4.51 ms | 4.16 ms | 7 of 8 |
| 1,024 | 20.77 ms | 19.14 ms | 6 of 8 |
| 4,608 | 107.11 ms | 93.09 ms | 8 of 8 |

These local observations exclude file parsing, signature verification
and browser rendering. The number of pairs is too small to predict a
general speedup for other machines.
