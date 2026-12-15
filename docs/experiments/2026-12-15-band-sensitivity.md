# Should repeated switches trigger another batch?

15 December 2026. Exploratory analysis of one memory experiment and paired simulations.

**Recommendation for the RC.** Keep the current repetition plan and report
the separated bands and their order. In a simulated balanced mixture the
extra batch improves the error against a population median. It also nearly
doubles measurement cost and often produces a number between the two
operating levels. A single sustained shift escapes the proposed rule.
The experiment that motivated this analysis has no second batches to
establish the benefit on the measured host.

## Replay of the complete Standard series

The [memory worker experiment](2026-12-15-memory-workers.md) has twelve
paired blocks of `memory.bandwidth` 3.0.0 `sequential_copy.multi`, 96 MiB
per worker, CPUs 4 and 22 available, with no individual worker binding.
Arm A creates workers for each repetition. Arm B keeps workers alive.
The replay checks all 24 CSVs against the plan and summary. Each contains
two warmups and seven consecutive measured rates. The calculations use
all 168 measured observations, in order, with no trimming. Pilot runs
are outside the paired design.

| Arm | Median CV | Median scaled relative MAD | CV above 15% | Actual extensions | Additional under proposal |
| --- | ---: | ---: | ---: | ---: | ---: |
| A | 37.15% | 1.36% | 9/12 | 0/12 | 5/12 |
| B | 6.17% | 2.50% | 1/12 | 0/12 | 0/12 |

A blocks 4, 6, 7, 8 and 9 have 5, 4, 6, 6 and 3 switches respectively.
The four other high-CV A series each contain one isolated observation far
from the rest. The high-CV B series fails the narrow-band screen. The
proposal requests 35 additional measured repetitions, up 41.7% in A and
20.8% overall. Including the 48 original warmups gives a 16.2% increase
in repetitions. These counts cannot predict elapsed time or the results
of the missing second batches. The 12 blocks on one host provide descriptive
evidence only. The rule comparison was chosen after observing the campaign.

## Rules and estimands

Both rules look once after n measured values, 7 for Standard and 11 for
Deep. A positive decision pools the original values with the next n and
reports the median of all 2n values. There is no third look. Each trajectory
provides the same observations to both rules.

* **Current** requires both sample CV and 1.4826 × MAD / median above 0.15.
* **Proposal** also extends if CV exceeds 0.15 and two separated bands
  recur. On a sorted copy, each band must have at least max(2, ceil(n/4))
  points, width max/min at most 1.15 and upper minimum / lower maximum at
  least 1.25. The original sequence must cross the gap at least twice.
  A single transition is a separate diagnostic. The input here is contiguous
  and positive, as required for temporal interpretation in `reliability.rs`.
* **CV alone** is shown as a cost reference. It does not determine either
  policy's estimate.

The primary loss is the mean absolute relative error of the reported
median, 100 × mean(|estimate / target − 1|). A secondary measure counts
errors exceeding 20%. On stationary series the target is the marginal
population median. On changing series the target is the latent median at
observation 2n. That question evaluates an early estimate of the final
state at a common horizon. It differs from estimating a whole-run median,
dispersion or a ratio of final to initial performance. The simulations
index change by repetition and assume the same potential observations
under both rules. They exclude duration feedback, calibration, warmup
effects, failed repetitions and interactions with subsequent metrics.

## Scenarios and uncertainty

The first four scenarios reuse the trajectories, seeds and targets of the
[adaptive coverage study](2026-12-15-adaptive-coverage.md). The same Python
functions calculate sample CV, relative MAD and medians. The script runs
that study's reference checks. All noises below are independent normal
draws on the log scale unless specified otherwise.

| Scenario | Data and target |
| --- | --- |
| IID | Log standard deviation 0.22 and median 1 |
| AR | Stationary log AR(1), coefficient 0.8, marginal log standard deviation 0.22 and median 1 |
| Drift | Log location declines linearly from 0 to −0.60, log standard deviation 0.08, terminal target exp(−0.60) |
| Mixture | Equiprobable independent levels 0.5 and 1, log standard deviation 0.01, population median √0.5 by log symmetry |
| Tail down / up | Independent 5% chance of multiplying level 1 by 0.5 or 2 respectively, log standard deviation 0.02. Inverting each mixture CDF yields medians 0.998681 and 1.001321 |
| Step down / up | One permanent shift between 1 and 0.5 in either direction after a uniformly drawn 1 to n−1 observations, log standard deviation 0.01, target the second level |
| Start high / low | Start at 1 or 0.5, independently change to the other level with probability 0.15 at each boundary, log standard deviation 0.01, target the level at 2n |

The 20 cells each use 20,000 independent trajectories. Python's
`random.Random` seed is 20261215 + 100n + scenario index from 0 through
9 in table order, taking each direction in order. Intervals below describe
Monte Carlo variability for the stated models. They exclude model
uncertainty, host diversity and the choice of thresholds. They are
pointwise, with no adjustment for multiple scenarios.

### Extensions and work

The first three rates are percentages of trials. Extra counts trajectories
where only the proposal extends. The interval is the 95% Wilson interval
for the probability of an extra extension in percent. Work is the increase
in measured repetitions relative to the current rule, 100 × extra /
(20,000 + current extension count).

| Scenario | n | CV alone | Current | Proposal | Extra | Extra rate interval | Work increase % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| IID | 7 | 82.84 | 60.31 | 60.91 | 119 | 0.50–0.71 | 0.37 |
| IID | 11 | 90.96 | 71.46 | 71.47 | 3 | 0.01–0.04 | 0.01 |
| AR | 7 | 31.61 | 21.16 | 21.28 | 23 | 0.08–0.17 | 0.09 |
| AR | 11 | 45.12 | 33.40 | 33.41 | 3 | 0.01–0.04 | 0.01 |
| Drift | 7 | 19.20 | 10.96 | 11.02 | 11 | 0.03–0.10 | 0.05 |
| Drift | 11 | 10.89 | 6.55 | 6.55 | 0 | 0.00–0.02 | 0.00 |
| Mixture | 7 | 98.55 | 0.00 | 81.11 | 16223 | 80.57–81.65 | 81.11 |
| Mixture | 11 | 99.92 | 0.00 | 93.11 | 18622 | 92.75–93.45 | 93.11 |
| Tail down | 7 | 30.47 | 0.01 | 4.11 | 820 | 3.83–4.38 | 4.10 |
| Tail down | 11 | 43.00 | 0.00 | 1.41 | 282 | 1.26–1.58 | 1.41 |
| Tail up | 7 | 30.36 | 0.00 | 3.94 | 789 | 3.68–4.22 | 3.94 |
| Tail up | 11 | 42.78 | 0.00 | 1.50 | 301 | 1.35–1.68 | 1.50 |
| Step down | 7 | 100.00 | 0.00 | 0.00 | 0 | 0.00–0.02 | 0.00 |
| Step down | 11 | 100.00 | 0.00 | 0.00 | 0 | 0.00–0.02 | 0.00 |
| Step up | 7 | 100.00 | 0.00 | 0.00 | 0 | 0.00–0.02 | 0.00 |
| Step up | 11 | 100.00 | 0.00 | 0.00 | 0 | 0.00–0.02 | 0.00 |
| Start high | 7 | 62.59 | 0.00 | 16.59 | 3317 | 16.08–17.11 | 16.59 |
| Start high | 11 | 80.23 | 0.00 | 31.32 | 6264 | 30.68–31.97 | 31.32 |
| Start low | 7 | 62.25 | 0.00 | 16.25 | 3250 | 15.75–16.77 | 16.25 |
| Start low | 11 | 80.16 | 0.00 | 32.48 | 6495 | 31.83–33.13 | 32.48 |

### Error and large misses

Errors and rates use percentages. Δ is the paired change in mean absolute
relative error in percentage points, calculated before rounding. Negative
values favour the proposal. Where at least 100 trials change decision,
the reported half width is 1.96 times the sample standard deviation of
the paired changes divided by √20,000. Parentheses give the count for
sparser differences. A dash means no simulated decision changed.

| Scenario | n | Current error | Proposal error | Δ | Current misses | Proposal misses |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| IID | 7 | 6.50 | 6.46 | -0.04 ± 0.01 | 2.00 | 1.95 |
| IID | 11 | 5.08 | 5.08 | -0.0008 (3) | 0.49 | 0.48 |
| AR | 7 | 14.21 | 14.21 | -0.0058 (23) | 25.32 | 25.30 |
| AR | 11 | 12.28 | 12.28 | +0.0001 (3) | 18.91 | 18.91 |
| Drift | 7 | 55.79 | 55.78 | -0.0126 (11) | 99.94 | 99.94 |
| Drift | 11 | 56.32 | 56.32 | — | 99.99 | 99.99 |
| Mixture | 7 | 34.55 | 29.04 | -5.51 ± 0.17 | 100.00 | 81.14 |
| Mixture | 11 | 34.34 | 29.36 | -4.98 ± 0.17 | 100.00 | 83.02 |
| Tail down | 7 | 0.78 | 0.76 | -0.027 ± 0.007 | 0.01 | 0.00 |
| Tail down | 11 | 0.63 | 0.62 | -0.007 ± 0.001 | 0.00 | 0.00 |
| Tail up | 7 | 0.81 | 0.77 | -0.04 ± 0.02 | 0.03 | 0.01 |
| Tail up | 11 | 0.62 | 0.62 | -0.007 ± 0.001 | 0.00 | 0.00 |
| Step down | 7 | 50.57 | 50.57 | — | 50.80 | 50.80 |
| Step down | 11 | 50.02 | 50.02 | — | 50.27 | 50.27 |
| Step up | 7 | 25.12 | 25.12 | — | 49.82 | 49.82 |
| Step up | 11 | 25.06 | 25.06 | — | 49.75 | 49.75 |
| Start high | 7 | 42.03 | 39.22 | -2.81 ± 0.25 | 48.04 | 45.23 |
| Start high | 11 | 41.70 | 37.77 | -3.93 ± 0.34 | 49.41 | 45.92 |
| Start low | 7 | 29.85 | 27.46 | -2.40 ± 0.23 | 47.67 | 45.08 |
| Start low | 11 | 32.49 | 29.04 | -3.45 ± 0.34 | 49.74 | 45.88 |

## Why pooling can improve the loss while obscuring the levels

For a balanced mixture the true population median is in a region of
vanishingly low density. With an odd sample the empirical median usually
lands on one of the levels. Pooling to an even sample with equal numbers
on each side can instead average two observations spanning the gap.
In the noisy mixture the percentage of estimates strictly between 0.6 and
0.9 rises from zero to 18.86% for Standard and 16.98% for Deep. The
remaining large-error rates are 81.14% and 83.02%. An estimate close
to the target can still describe a rate rarely observed in either state.

An exact check removes the noise and counts binary sequences. This checks
the switching logic and tied counts only. The noiseless balanced distribution
has no unique population median. With odd n the initial MAD is zero.
For k low observations meeting both support requirements, two of the
C(n,k) possible orders have only one transition. All remaining orders
satisfy the CV condition at these levels. Summing C(n,k) − 2 over
eligible k gives the extension count. Multiplying each term by C(n,n−k)
before summation counts the full trajectories where this extension pools
equal numbers from both levels.

| n | Exact extension probability | Exact probability of extension and pooled tie |
| ---: | ---: | ---: |
| 7 | 104/128 = 81.25% | 3108/16384 = 18.97% |
| 11 | 1902/2048 = 92.87% | 695310/4194304 = 16.58% |

The separation flag can disappear after extension. This happened for
all 119 extra Standard IID batches and 762 of 820 extra Standard batches
with occasional downward tails. Even in the balanced noisy mixture it
happened in 472 of 16,223 extra Standard batches. A future trial of
the rule should retain the original decision and ordered measurements.

The proposal barely changes the AR and drift results. A one-way step
can leave the estimated median on the earlier plateau about half the
time. The relative loss is larger when performance halves because the
denominator is then smaller. With recurrent changes, extra measurements
reduce mean terminal error by roughly 2 to 4 points while about 45% of
estimates still miss the final level by over 20%. The simulated gains
depend on the objective. A future policy decision would benefit from
a prespecified loss and cost budget and complete paired 2n runs on
independent machines, including both worker arrangements.

## Reproduction

The simulation needs Python 3.10+ and the standard library. It reads no
campaign data by default and writes results to standard output. The optional
replay reads only `plan.json`, `analysis.json` and the 24 named block CSVs
from a supplied directory. The single Python process runs without workers.

```sh
nice -n 10 timeout 70s python3 -B scripts/study-bands.py
nice -n 10 timeout 70s python3 -B scripts/study-bands.py --pairs "$PAIRS" --observed-only
```
