# Adaptive median intervals and SHA-256 sensitivity

2026-12-15 · Offline experiment · Development models only

**The two CPU and memory sampling schedules retain at least 97.48% coverage for a single fixed population median under independent, identically distributed continuous sampling.** With stationary serial dependence in the experiment below, coverage falls to 64–66%. In a two-mode distribution, high interval coverage coexists with about 34% mean absolute relative error in the reported median. A quiet stability flag alone gives little assurance about precision.

## Reproduce the calculations

Run from the repository root. The [study script](../../scripts/study-sampling.py) uses only the Python standard library by default. It reads the six archived JSON files without modifying them. The commands below bound elapsed time and pin each process to one allowed CPU on Linux. Substitute another allowed CPU for 0 where needed.

```sh
timeout 75s nice -n 15 taskset -c 0 python3 -B scripts/study-sampling.py
```

The optional direct comparison needs a local Rust toolchain and cached dependencies. It links a temporary reader to the same statistics library used by the agent, passes vectors on standard input and removes the reader on exit. It issues no network requests.

```sh
timeout 75s nice -n 15 taskset -c 0 cargo build --offline --locked --jobs 1 --package darcbench-protocol
timeout 75s nice -n 15 taskset -c 0 python3 -B scripts/study-sampling.py --check-rust target/debug/libdarcbench_protocol.rlib
```

The recorded run used CPython 3.12.3 and Rust 1.97.1. The script checks integer binomial endpoints against the implementation's log-space recurrence for every size from 1 through 256. It also checks the profile, odd and even median, and robust-spread examples in [stats.rs](../../crates/darcbench-protocol/src/stats.rs).

The direct comparison passed for **1,237 vectors**. These comprise 213 retained historical series and 1,024 simulated prefixes and full series, using 64 trajectories per scenario and schedule for this separate check. The comparison covers count, extremes, mean, median, sample standard deviation, coefficient of variation, raw median absolute deviation, both current interval endpoints when present, and the stability decision. The numerical tolerance is 10⁻¹² relative or 10⁻¹⁴ absolute. No interval below six observations is represented by a pair of sentinel values in the comparison only.

## What the implementation selects

The [profile defaults](../../crates/darcbench-core/src/module.rs) and [repetition loop](../../crates/darcbench-core/src/harness.rs) give CPU and memory one opportunity to extend each metric. Standard starts with 7 measured observations after 2 warm-ups. Deep starts with 11 after 3 warm-ups. Quick and Endurance cycles normally have 5 measured observations without extension or a median interval. I/O modules use a fixed schedule. The experiment models positive finite observations after warm-up.

Let m denote the ordinary sample median, averaging the two central values at even sizes. Both [CPU](../../crates/darcbench-core/src/cpu_mixed.rs) and [memory](../../crates/darcbench-core/src/memory_bandwidth.rs) use the same strict first-stage rule.

- CV is the sample standard deviation with divisor n − 1 divided by the sample mean.
- Relative MAD is 1.4826 × median(|Xᵢ − m|) / m.
- Extend only when **both** exceed 0.15. Append exactly n measured observations. Compute the published median and interval from all 2n values. Otherwise publish the first n. Keep outliers throughout.
- The final spread check in this experiment uses the same 0.15 bound. The [validator](../../crates/darcbench-report/src/validate.rs) applies a separate 0.25 bound and other eligibility rules. No simulated flag implies a result state.

The agreement between the exact and logarithmic calculations says nothing about whether a host satisfies the sampling assumptions.

## Exact coverage at two possible sample sizes

For a continuous population with fixed median θ and IID draws, the number of observations below θ in a sample of size n is binomial with probability 1/2. With zero-based sorted values, choose the largest k with

```text
40 × sum(C(n, i), i = 0…k) ≤ 2ⁿ.
```

The reported interval is [x[k], x[n−1−k]]. At a fixed size its coverage equals one minus twice the lower-tail probability through k. For n below six even the whole observed range fails the 95% requirement.

The two candidate samples overlap. Imagine drawing 2n observations before selecting a stopping point. Write A and B for the counts below θ in the first and second halves. They are independent Binomial(n, 1/2) variables. With j the endpoint at size 2n, both intervals contain θ exactly when

```text
k < A < n − k    and    j < A + B < 2n − j.
```

Summing C(n, A) × C(n, B) / 2²ⁿ over these pairs gives the exact probability in the last column. **Whenever both cover, either stopping decision covers.** This gives a lower bound for any choice between these two sizes. The simpler union bound subtracts the sum of both miss probabilities from one. Percentages are per metric.

| n | k | Fixed n | j | Fixed 2n | Union lower bound | Both cover |
|---|---|---|---|---|---|---|
| 7 | 0 | 98.43750 | 2 | 98.70605 | 97.14355 | 97.49756 |
| 11 | 1 | 98.82812 | 5 | 98.30995 | 97.13807 | 97.48168 |

The bound describes unconditional repeated sampling. It does not promise the same coverage conditional on extending, simultaneous coverage across metrics, or coverage after repeated extra looks. Drift and autocorrelation also break the argument.

## Simulation design and results

Each of eight cells uses 20,000 independent trajectories, for 160,000 trajectories overall. The script uses Python's `Random.gauss` with seed 20261215 + 100n + scenario index, numbered 0 through 3 below. Each trajectory supplies both fixed samples and the adaptive result. Only the first n observations decide whether the second half enters the adaptive result. Warm-up effects, cross-metric interference, missed observations and operating system constraints are outside this simulation.

1. **IID** draws X = exp(Y) with independent Y distributed as N(0, 0.22²). The population median is 1.
2. **AR** starts Y₀ in the same stationary normal distribution. Subsequent Y values equal 0.8 times the previous value plus independent N(0, (0.22 × 0.6)²) innovations. X = exp(Y) retains the IID case's marginal distribution and median.
3. **Drift** sets Xᵢ = exp(−0.60 i/(2n−1) + εᵢ) for i from 0 to 2n−1 with independent εᵢ distributed as N(0, 0.08²). There is no fixed population median. For an operator interested in performance at the end of the planned horizon, the common target is exp(−0.60). These rows measure containment of that terminal target. An early stop effectively predicts a future operating point.
4. **Mixture** draws X = S × exp(ε) independently, with equally probable S values 0.5 and 1 and independent ε distributed as N(0, 0.01²). Symmetry on the log scale gives median √0.5. This is a stress case for two separated operating modes.

All columns below are percentages. The three hit rates indicate containment of the target. *CV* counts first-stage CV values above 0.15. *Extend* requires the MAD gate too. *Flag* applies both gates to the selected series. *Large, unflagged* counts trajectories with absolute relative error above 20% and no final spread flag, divided by **all** trajectories. The 20% threshold is an analysis diagnostic.

| Scenario | n | Fixed n hit | Fixed 2n hit | Adaptive hit | CV | Extend | Flag | Large, unflagged |
|---|---|---|---|---|---|---|---|---|
| IID | 7 | 98.41 | 98.61 | 98.19 | 82.84 | 60.31 | 54.52 | 1.65 |
| IID | 11 | 98.96 | 98.36 | 98.42 | 90.96 | 71.46 | 67.44 | 0.41 |
| AR | 7 | 67.42 | 67.35 | 65.72 | 31.61 | 21.16 | 14.71 | 22.21 |
| AR | 11 | 67.91 | 64.44 | 64.33 | 45.12 | 33.40 | 26.53 | 15.18 |
| Drift | 7 | 0.01 | 2.85 | 0.23 | 19.20 | 10.96 | 10.31 | 89.68 |
| Drift | 11 | 0.00 | 0.01 | 0.00 | 10.89 | 6.55 | 6.40 | 93.59 |
| Mixture | 7 | 98.55 | 98.64 | 98.55 | 98.55 | 0.00 | 0.00 | 100.00 |
| Mixture | 11 | 98.80 | 98.35 | 98.80 | 99.92 | 0.00 | 0.00 | 100.00 |

For an estimated proportion p the Monte Carlo standard error is √(p(1−p)/20000). A normal 95% half-width is at most 0.70 percentage points per cell. With zero observed events the one-sided exact 95% upper bound is 1 − 0.05^(1/20000), about 0.015%. Rounded zeroes may hide small nonzero counts. The mixture produced zero extensions at both sizes. The synthetic settings were chosen to test specific failure modes. These percentages give no estimates of their prevalence in production.

### Error and selection

Each relative error is 100 × (median / target − 1). The first two columns of estimates are its mean and mean absolute value for the selected series. *Stop* and *Extend* show mean **first-stage** errors conditional on the decision, omitting groups smaller than 100. The final column compares adaptive and fixed 2n errors on each identical trajectory. It reports the mean difference in percentage points ± 1.96 times the paired sample standard error. These intervals quantify simulation uncertainty only.

| Scenario | n | Signed % | Absolute % | Stop % | Extend % | Adaptive minus fixed 2n |
|---|---|---|---|---|---|---|
| IID | 7 | +0.33 | 6.50 | +0.34 | +0.53 | +0.03 ± 0.06 |
| IID | 11 | +0.15 | 5.08 | +0.06 | +0.34 | +0.02 ± 0.04 |
| AR | 7 | +1.75 | 14.21 | +1.80 | +1.99 | +0.45 ± 0.13 |
| AR | 11 | +1.16 | 12.28 | +1.38 | +1.10 | +0.35 ± 0.11 |
| Drift | 7 | +55.79 | 55.79 | +58.78 | +58.76 | +20.64 ± 0.15 |
| Drift | 11 | +56.32 | 56.32 | +58.02 | +57.86 | +21.23 ± 0.12 |
| Mixture | 7 | +5.70 | 34.55 | +5.70 | — | +0.22 ± 0.43 |
| Mixture | 11 | +5.39 | 34.34 | +5.39 | — | +0.07 ± 0.43 |

The IID paired shifts are small relative to Monte Carlo uncertainty. Under autocorrelation, an entire block can remain high or low while the within-block spread looks small. Under drift, early stopping omits later, lower observations. Extending every series still averages different operating points and cannot by itself identify terminal performance.

In the mixture, an odd-sized sample has a majority from one mode. The median and the median absolute deviation can both be determined by that majority while the CV notices the other mode. A wide interval can span both modes and contain the population median even when the reported point lies far away. Keep time-ordered repetitions and report both spread measures, the extension decision and the interval width. Assess repeated runs under controlled operating conditions before using the rule to support comparison claims.

## SHA-256 sensitivity in the archived runs

The [August corpus](../../corpus/2026-08/) contains six provisional, partial results. All declare `dbs/0.1.0-dev`. The script reconstructs the historical summaries for all 213 metrics retaining samples, excludes warm-ups and failed attempts according to the producers, and checks their original interval convention. Another 27 metrics retain only a summary. Applying the current exact interval to the retained samples changes 120 recorded intervals. That difference is expected under the historical approximation. The script leaves the files intact and performs no cryptographic signature checks.

The calculation uses the ten [CPU anchors](../../crates/darcbench-scoring/src/reference.rs) and the historical [aggregation rules](../../crates/darcbench-scoring/src/model.rs). It recomputes Compute and both CPU facets from CPU medians, the stability multiplier from the median CV across the referenced metrics, and Total using the recorded non-CPU category scores and weights. It verifies these against the original cards, including uncapped Total. Efficiency equals Compute numerically for these six baskets, so it supplies no independent evidence about SHA sensitivity here.

For a counterfactual change by a factor r to **both** SHA-256 rates at fixed CV, the equal-weight geometric mean of ten CPU ratios changes by r^(2/10). Each five-item CPU facet changes by r^(1/5). The uncapped Total changes by r^(0.2 × 0.26 / W), where W is the sum of measured category weights. W equals 0.58 for these Quick runs and 0.84 for these Deep runs. Each scenario reapplies the cap at four times the weakest measured category.

The factor 7 tests the instruction-set sensitivity discussed in [field evidence](../FIELD-EVIDENCE.md). It is a hypothetical perturbation holding all other measurements fixed. The experiment cannot identify a causal hardware speedup from these hosts. The figures below illustrate sensitivity only. SHA ×7 raises Compute and each CPU facet by 47.58%.

| Run prefix | Profile | Compute | Compute ×7 SHA | Total | Total ×7 SHA | Total change | Cap active after |
|---|---|---|---|---|---|---|---|
| 091150b5 | deep | 716.47 | 1057.35 | 1145.96 | 1292.66 | 12.80% | no |
| 50437d01 | quick | 475.64 | 701.93 | 721.04 | 858.48 | 19.06% | no |
| 74bbe75a | deep | 339.55 | 501.09 | 649.44 | 732.58 | 12.80% | no |
| 80a1e5d0 | quick | 312.70 | 461.47 | 383.98 | 457.17 | 19.06% | no |
| 90e392e0 | deep | 473.85 | 699.30 | 1185.47 | 1337.23 | 12.80% | no |
| f63fb2c0 | quick | 686.50 | 1013.12 | 732.21 | 871.77 | 19.06% | no |

The observed score response depends on the measured basket and could differ when the cap binds. Neither this replay nor the simulations calibrate reference anchors, establish hardware rankings, or justify a change in model weights. The archived results continue to use their source model. No scores or signed observations were rewritten.
