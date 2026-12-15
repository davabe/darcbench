# Reading performance changes over time

2026-12-15 · Descriptive experiment · No host workloads

A global retention number can hide a loss in one metric. A short series can finish near its opening value while switching repeatedly between two levels. The [diagnostic report](../../crates/darcbench-report/src/reliability.rs) makes both patterns visible without changing scores, sampling decisions, existing signatures or rankings.

## What the report compares

The public function `darcbench_report::performance_diagnostics(&bundle)` returns a separate serializable value. It reads the observations without mutating the bundle. Validate the source separately before interpreting it. The [HTML renderer](../../crates/darcbench-report/src/html.rs) shows the verification result and labels the original agent's interpretation as such. These diagnostics do not infer a thermal limit, CPU credits, contention or a storage cache transition.

**Short runs.** Keep finite, positive measured repetitions in recorded order, ignoring warm-ups. Retain counts of unusable attempts and series with only a summary. Let n count all measured attempts, including failures. At each end take max(2, floor(n/3)) scheduled positions. Require five usable observations overall, known positions and complete success in both windows. The trace restores the positions of successful WordPress requests and deployment trials when they can be verified. For example, five successful starts taking 100, 100, 100, 50 and 50 ms followed by two failures provide zero of two closing observations. Compressing successes would incorrectly report 200% retention. A failure in the middle stays visible without moving either window. The ratio of closing to opening medians is retention for throughput. Invert the ratio for latency. Each even-length window uses the average of its middle two values. This general screen is distinct from the [storage module's write-specific field](../../crates/darcbench-modules/src/storage_mixed.rs). In particular, each short window contains two observations at n = 5. A single extreme near either end can still move that comparison.

For Web latency with recorded schedules, a positive latency may describe
only a small fraction of the offered requests. The change diagnostic
excludes a measured window if any request failed or the generator signaled
saturation. A p99 comparison also requires at least 100 successes per
window. The per-window observations remain available. One regression
uses three windows with 150 successes at 1 ms followed by two windows
with one success at 0.5 ms and 149 errors each. The previous diagnostic
gave 200% retention. The new one records zero usable closing windows
out of two, while retaining both 0.5 ms observations and all 298 errors.

**Cycling runs.** Reuse [the scoring model's per-metric retention](../../crates/darcbench-scoring/src/sustained.rs), including its complete-cycle selection and first and last windows of max(1, floor(complete cycles/3)). A cycle is complete for this calculation if it has every module producing a completed or degraded result in at least one cycle. The model needs at least two complete cycles and positive measurements in both windows. The opening and closing windows each contain just one cycle for two through five complete cycles. One Endurance cycle never becomes a short-run retention estimate. The model flags aggregate retention strictly below 95%.

Model completeness can differ from coverage of the requested plan. For example, if a requested module never completes, it never enters the observed basket. The cycle table in the diagnostic data shows missing, failed and cancelled modules separately. It also lists the modules with an explicit `ExternalLoad` warning, even when their attempts were interrupted. An observed external load alone cannot establish the cause of a change in performance. A cycle recorded only in telemetry can reveal a gap in module evidence. No cycle or measurement is imputed from a requested duration.

The diagnostic also requires every metric observed in complete cycles to
cover each cycle in its two endpoint windows before displaying the overall
retention and leave-one-out results. The signed model can compute a median
from the surviving values in a partially populated window. For example,
six completed storage cycles with 100, 100, 100, 100, 100 and 99 operations
per QD1 repetition retain only one of the two closing p99 values. If each
published rank is 0.06 ms, the historical formula gives 100% retention.
The report shows 2/2 opening and 1/2 closing coverage, withholds that
comparison and still compares the eight fully covered primary metrics.
Gaps between the windows do not move either boundary.

A second, descriptive comparison uses the first and last complete cycles only. It records both indices, both observed values and a direction-adjusted ratio. A missing metric at either endpoint withholds the comparison. Consider 15 complete cycles with throughput 200 for two cycles, 100 for eleven cycles and 30 for two cycles. Both five-cycle window medians are 100. Window retention is 100% while the final cycle delivers 15% of the first cycle's rate. Reversing the series gives 100% and 666.7% respectively. The two-point comparison is sensitive to transient load. It has no effect on scoring.

For every metric, `within_cycle_retention` repeats the short-run comparison
inside each comparable cycle with sufficient evidence. Include measured
series from partial cycles. Report the number compared, the minimum,
median, maximum and count strictly below the existing 95% floor. Every
eligible cycle contributes one ratio regardless of its duration. The
floor is a descriptive reference. Repeated ratios on one machine can
be correlated.

Six cycles of 140, 100, 100, 100 and 40 units of throughput have identical
cycle medians, 100% retention between cycles and no middle-range or
separated-band signals. Each cycle retains 70/120 or 58.33% within the
cycle. Reversing the five observations preserves the cycle comparison
and changes the within-cycle result to 171.43%. This distinction can
help investigate recurrent bursts even when the score stays constant.

If an early partial cycle has a measurement, `before_first_complete`
compares its earliest observation with the first complete cycle. For
throughput of 500 followed by 100 it reports 20%, versus 500% for
20 followed by 100. Both series can have 100% retention across the
complete cycles. The partial observation stays outside those windows.

If a measured metric continues past the last complete cycle, `after_scored_cycle` pairs the latest later cycle index with the ratio of its performance to the value in the scored cycle. As with retention, invert the ratio when lower values are better. This comparison uses two individual observations. It can exist with only one complete cycle, does not affect the category summaries and cannot establish a durable change.

For intertemporal spread, keep one positive metric value per measured cycle, in cycle-index order. A partial cycle can reveal a real observation in a subsystem that did run. Report how many medians are available across all recorded cycle indices. Compare within-cycle raw repetitions separately. Pooling them would conflate persistent changes between cycles with variation during one measurement. A degraded module still contributes observations, and the report counts those results. A missing metric, incompatible unit, changed version, changed direction or duplicate cycle cannot silently become an unchanged result.

**Category summaries.** Group metrics with anchors from the source scoring model. Give each observed, comparable metric one vote in the median retention and show the lowest retention and its key alongside the median. Report both the number compared over the number observed and the number triggering a spread screen over the number screened. A metric triggering both within and across cycles counts once. Unanchored metrics remain visible individually. A module producing no measurement has no inferred retention. These are descriptive summaries of the observed basket, without category weights, penalties or a new score.

## Telemetry coverage and endpoint alignment

The [recorded diagnosis](../../crates/darcbench-report/src/diagnosis.rs) for a new cycling run uses zero-based `telemetry.cycle_windows` coordinates. Each `[start, end)` indexes telemetry events captured during one cycle. Retention and the telemetry comparison select the same **complete cycle indices**. Retention uses per-cycle metric medians. Frequency, temperature and steal use arithmetic means over valid observations inside those groups of cycles. Longer cycles can contribute more ticks. The observations cover all workloads in each selected cycle, so an individual kernel cannot be blamed from these means.

Temperature and frequency are point observations. The first CPU interval in each selected cycle may start in a different cycle and is excluded from endpoint steal averages. Require at least two usable values per endpoint and at least one from every required cycle in that endpoint. A missing cycle, empty range or unavailable sensor can therefore leave a trend undetermined. Overlapping, reversed or out-of-bounds ranges suppress endpoint comparisons. This is a defensive check on coordinates supplied by the caller. An event log is needed to check the original readings against signed summaries.

Across the full run, including partial cycles, valid CPU ticks can still show variable steal, and a cgroup interval with a positive throttling delta can still show throttling in that subtree. Other processes may share it. High closing steal can be reported independently when the opening mean is missing. A rise requires both means. When `steal_windows_available` is false, a numeric zero in the legacy mean fields can be a placeholder. The compatibility function `diagnose` lacks cycle coordinates and explicitly labels its first and last thirds of **ticks**. Existing signed explanations are preserved.

## Exploratory screens

The thresholds below are **uncalibrated**. They label observations for inspection. They have no measured false-positive rate, no confidence level and no effect on repetitions. Range ratios always use larger divided by smaller. They measure magnitude independently of whether larger is better.

- Show the maximum divided by minimum when at least two usable values exist. A single extreme stays visible.
- For successive observed positions, calculate the larger-to-smaller ratio. Report the median of these ratios. Skip adjacent comparisons that cross a failed repetition or a missing cycle index. A steady ratio near one can coexist with an isolated transition.
- At n ≥ 5, drop floor(n/4) values from each end of a sorted copy. Flag a middle range ratio at least 1.25. The original time order never changes.
- Also at n ≥ 5, search adjacent sorted values for a gap ratio at least 1.25. Each side must contain at least max(2, ceil(n/4)) observations and have maximum/minimum at most 1.15. Use the original observed order to count changes of side. One change and repeated switches are distinct labels. Neither establishes population bimodality. A gap in recorded repetition or cycle indices suppresses the transition label because intervening changes are unknown. Full and middle ranges retain the observed values.

A missing ratio or an unscreened series means insufficient evidence. Even a negative screen can miss a slow trend, an unbalanced mixture or noisy overlapping bands.

## Deterministic experiment

From the repository root with Rust dependencies cached, run the offline tests.

```sh
cargo test --offline --locked --jobs 2 --package darcbench-scoring --lib sustained::tests
cargo test --offline --locked --jobs 2 --package darcbench-report --lib diagnosis::tests
cargo test --offline --locked --jobs 2 --package darcbench-report --lib reliability::tests
```

The short-series experiment uses throughput values in arbitrary units. The single-transition and alternating examples have identical sorted observations. The two patterns should therefore agree on their distributional summaries while differing in time order. Ratios in the table are rounded for display.

| Observations in order | Retained | Full range | Middle range | Median adjacent ratio | Screen |
|---|---|---|---|---|---|
| 100 repeated seven times | 100% | 1.00 | 1.00 | 1.00 | None |
| 100, 90, 80, 70, 60, 50, 40 | 47% | 2.50 | 1.80 | 1.15 | Wide middle |
| 100, 100, 100, 500, 100, 100, 100 | 100% | 5.00 | 1.00 | 1.00 | None |
| 100, 100, 100, 100, 50, 50, 50 | 50% | 2.00 | 2.00 | 1.00 | One transition |
| 100, 50, 100, 50, 100, 50, 100 | 100% | 2.00 | 2.00 | 2.00 | Repeated switches |

Both two-level examples have sample CV about 34% and zero MAD. They would miss the CPU and memory extension rule requiring both CV and relative MAD above 15%. The single extreme also has zero MAD despite a CV near 96%. It remains visible in the full range, but one value cannot establish a second band.

The cycling experiment builds six cycles of ten Compute metrics. One metric drops from 100 to 70 after cycle three, while the other nine keep medians of 100. A second metric switches between two levels within one cycle. The scorer's overall retention is 0.7^(1/10), about 96.5%, above the existing decline threshold. The category median is 100%, the lowest retention is 70%, and two distinct metrics trigger spread review. The test stores cycles in reverse order, verifies the same per-metric retention as the scorer and checks that the original order survives. A separate test keeps five recorded cycles with only three complete ones, so an early extreme remains visible in the range without entering the opening retention window.

### Synthetic interrupted runs

In the late-measurement fixture two modules complete cycles 0 and 1 at 100 units. In cycle 2 the first module produces 40 units and the other is cancelled with an external-load warning. Model retention remains 100% and the diagnostic records 40% of scored throughput in cycle 2. If the metric measures latency instead, the direction-adjusted ratio becomes 2.5. The warning stays attached to the cancelled attempt. Recording that attempt without measurements leaves the score unchanged.

The telemetry fixture contains three complete cycles of four ticks each and a cancelled fourth cycle of twelve ticks. Frequency stays at 3,000 MHz and temperature at 40 °C before the cancellation cycle, then changes to 500 MHz and 90 °C. Steal rises from 1% to 60%. A separate 99% interval crosses the start of cycle 2. A comparison by thirds of all 24 ticks reports rising temperature. The aligned comparison uses cycles 0 and 2, showing zero change in mean temperature or frequency and closing steal of 1%. Whole-run steal variability and a throttled cgroup interval in the cancelled cycle remain visible. The example establishes the difference between the two time windows without identifying a cause.

## Historical replay

The [archived runs](../../corpus/2026-08/) have no repeated Endurance cycles. They exercise short-run diagnostics only. The test verifies original digests, signatures and score recomputation after deriving diagnostics and rendering HTML.

| Run prefix | Metrics observed | Compared and screened | Spread signals | Separated bands |
|---|---|---|---|---|
| 091150b5 | 47 | 40 | 2 | 0 |
| 50437d01 | 33 | 31 | 0 | 0 |
| 74bbe75a | 47 | 40 | 0 | 0 |
| 80a1e5d0 | 33 | 31 | 0 | 0 |
| 90e392e0 | 47 | 40 | 4 | 1 |
| f63fb2c0 | 33 | 31 | 0 | 0 |

Of 240 observations at the metric level, 213 have usable raw series and 27 retain only summaries. Six series warrant inspection. The most distinct example is `web.static/connections.plaintext` in [90e392e0](../../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json). Its eleven measurements alternate between approximately 13,900–14,200 and 23,400–24,100 connections per second. Short-run retention is about 101%. CV is about 26% and relative MAD about 4%. Web measurements use a fixed schedule. The observation illustrates how a narrow MAD can coexist with two levels. The corpus supplies no causal explanation or population-level estimate of this pattern's frequency.

## Why a wide interval can still cover

The [sampling study](2026-12-15-adaptive-coverage.md) derives exact bounds for a single fixed median, continuous IID observations and two possible sample sizes. For 7 or 14 observations the unconditional coverage lower bound is 97.49756%. For 11 or 22 it is 97.48168%. These bounds do not cover serial dependence, changing targets, conditional subgroup claims or simultaneous inference across metrics.

The study used 20,000 trajectories per scenario and schedule. Adaptive containment was about 98% in the independent lognormal case and 64–66% under stationary AR(1) dependence with coefficient 0.8. In the equally weighted two-mode case, containment exceeded 98% while the mean absolute relative error of the median exceeded 34% and no trajectory extended. In the drift scenario the early measurements substantially overstated the terminal operating point. These results motivate retaining time order and examining variation even after a negative spread decision. The study evaluates the sampling rule, without calibrating any of the screens proposed here.
