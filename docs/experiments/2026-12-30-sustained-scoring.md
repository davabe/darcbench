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
