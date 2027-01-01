# DARCBench scoring system

The local Linux agent `0.3.0-rc.3` uses **`dbs/0.3.0-dev` with uncalibrated
DARC-REF-1 targets**. All three supported models set `uncalibrated = true`.
Use the scores to investigate a run. Start with its physical measurements,
coverage and verdict. A category scores 1000 when the weighted geometric
mean of its ratios is one. Faster and slower measurements can offset each
other. The index gives no estimate of a market percentile, application
speedup or price performance.

| Question | Where to look |
|---|---|
| What went into the number? | Metric keys, units, samples, module status, category contributors, weights and scored cycle |
| Can the calculation be reproduced? | Signature, evidence checks and score recomputation with the original model |
| Can two results be compared? | Workload and environment checks in [section 6](#6-comparability-rules). Local comparison grants no ranking authority. |

## 1. Measurements and uncertainty

### 1.1 What a metric represents

For a repeated metric, `value` is the median of the usable measured
repetitions. An even sample uses the average of the central pair. Exclude
warm-ups. Keep flagged outliers. For timed network, static web, PHP and
Node.js series, zero marks a failed attempt. The summary needs at least
three positive measured values. The resulting estimate describes successes.
Check failure counts and warnings, since timeouts can preferentially remove
slow observations.

Some phases retain a single result with no repetition series. These include
both database modules, WordPress cold response and capacity, and deployment
build, speedup and image transfer measurements. Their summaries have
`n = 1` and no coefficient of variation (CV), median absolute deviation
(MAD) or confidence interval. An internally consistent summary cannot
reconstruct missing observations.

| Metric | What enters scoring | Evidence limit |
|---|---|---|
| Storage QD1 read and write p99 | Median of per-repetition nearest-rank p99 latencies | Withheld if fewer than 100 operations per measured repetition or a repetition lacks a tail value |
| Static web p99 | Median of usable repetition p99 values for successful responses, including delay from scheduled arrival | Below 100 successful requests in a nonempty repetition, p99 equals the maximum. The module warns and can still report a degraded series. |
| PostgreSQL read and write `latency_estimated_p95` | Normal approximation `mean + 1.645 × standard deviation` from pgbench, weight 0.5 each | The estimate shares the mean's input and can err in either direction. In workload 2.0.0 the printed moments must also agree with the transaction log. |
| PostgreSQL read and write `latency_p50`, `latency_p95`, `latency_p99` | Diagnostic in all three development models | Scheduled latency from the retained log includes client lag. The minimum counts are 2, 20 and 100 observations per phase. |

For `N` observations, the one-based p99 rank is `ceil(99 × N / 100)`.
For a reported value `v`, the counts must satisfy
`count(x < v) < rank ≤ count(x ≤ v)`.
[The I/O checks](experiments/2026-12-15-io-validation.md) also constrain
sums and elapsed time. They cannot sort the original operations again.
A [storage test](../crates/darcbench-modules/src/storage_mixed.rs) gives
a synthetic median of repetition p99s of 1 and a pooled p99 of 100.
An interval on the repetition median describes uncertainty in that median
alone.

**Web tail sensitivity.** Suppose 197 responses take 0.5 ms each and
two take 50 ms. The 198th observation in 199 is 50 ms. Add one fast
response and the 198th in 200 is 0.5 ms. If the same boundary changes
the median repetition p99, the isolated effect on a Standard run with
all other inputs fixed at their anchors is substantial. The Web factor
is `100^(1.25/7.25) = 2.2122` and the total factor before any cap is
`2.2122^(0.18/0.76) ≈ 1.2069`. With the historical 0.2 weights the
factor was `2.2122^(0.18/0.84) ≈ 1.1855`. This
[sensitivity test](../crates/darcbench-scoring/tests/model_contracts.rs)
holds mean latency and stability fixed. It does not predict a real score
change. Equal load fractions can also mean different arrival rates.
Inspect the absolute load, successes and ties for each repetition before
interpreting a difference.

### 1.2 Sampling and confidence intervals

The [workload profile](BENCHMARK-METHODOLOGY.md#workload-plans) sets the
schedule even when a subset is published as Custom. CPU and memory can
extend each Standard or Deep metric once. For positive measurements, the
initial sample CV and `1.4826 × MAD / median` must **both exceed 0.15**.
CV divides the sample standard deviation by the mean when the absolute
mean exceeds machine epsilon. Sample variance uses divisor `n − 1`.
MAD is the median distance from the sample median, available from three
observations. The factor 1.4826 puts it on a standard deviation scale
under normality. An extension adds the same number of measured
repetitions without more warm-ups.
All measured repetitions enter the final summary.

| CPU and memory schedule | Warm-ups | Measured | One-based interval ranks | Fixed-size coverage |
|---|---:|---:|---|---:|
| Quick, ReadOnly or one Endurance cycle | 1 | 5 | None | Even the full range covers only 93.75% |
| Standard | 2 | 7 | 1 to 7 | 98.43750% |
| Standard, extended | 2 | 14 | 3 to 12 | 98.70605% |
| Deep | 3 | 11 | 2 to 10 | 98.82812% |
| Deep, extended | 3 | 22 | 6 to 17 | 98.30995% |

These are **per-metric calculations assuming independent, identically
distributed continuous observations with a fixed median**. For sorted values
with one-based ranks, choose the largest integer `k ≥ 0` for which
`P(Binomial(n, 0.5) ≤ k) ≤ 0.025`. The interval runs from rank `k + 1` to
rank `n − k`. Coverage is one minus twice that lower tail. Below six
observations no such interval exists.

The adaptive procedure selects between two overlapping samples. Under
the same assumptions the probability that **both** candidate intervals
contain the median is about 97.49756% for 7 or 14 observations and
97.48168% for 11 or 22. These are unconditional lower bounds for the
selected interval. They provide no conditional guarantee after extension,
simultaneous coverage for a score card or confidence interval for Total.

The [sampling study](experiments/2026-12-15-adaptive-coverage.md) reports
20,000 simulated trajectories per scenario and schedule. With serial
correlation of 0.8 on the log scale, selected interval coverage fell to
65.72% and 64.33% respectively. A two-level mixture produced no extensions
and mean absolute relative errors above 34%. These scenarios illustrate
sensitivity to assumptions. They give no estimate of how often this occurs
on hosts. Inspect time order, spread and [separated bands](experiments/2026-12-15-band-sensitivity.md)
alongside the median.

## 2. From measurements to Total

For a second calculation, run the [offline score checker](../scripts/check-score.py)
from a source checkout. It uses Python's standard library and the frozen
reference fixtures for the three supported models. It makes no network
requests. Allow space for the decoded JSON in memory.

```bash
python3 -IB scripts/check-score.py /path/to/bundle.json
darcbench report "$RUN_ID" --score --json > score.json
python3 -IB scripts/check-score.py /path/to/bundle.json --breakdown score.json
```

It rebuilds category membership, facets, composites, the stability and
balance calculations, the weak-link cap and sustained retention. Add
`--diagnostics FILE` to compare the variation view from `report --diagnostics`
for the same run. For any supplied cycle dip rows the checker also
recomputes the baseline, coverage, lowest ratio and streak from recorded
values and checks them against the samples. It leaves series eligibility
to the agent. `--breakdown FILE` additionally checks the selected
cycle, measured ratios, category shares, effective weights, application
inputs and adjustments. The two checks can run together.
Numeric comparisons use a relative tolerance of
10⁻¹¹ or an absolute tolerance of 10⁻¹³ for independent floating-point
implementations. The checker compares counts, flags and membership
exactly. Near ties can change order under independent logarithmic
summation. After checking all category scores, it requires the cap to
name the first minimum among the positive-weight categories as emitted.
An arithmetic match can describe a failed, degraded or uncalibrated run.
Verify the signature, evidence and event log separately with `darcbench verify`.

### 2.1 Selection and normalisation

`ScoringModel::score_run` uses the supplied profile and module results.
It reads the reported values and summaries. Evidence validation separately
rebuilds summaries where samples exist.

1. Select the scored cycle as described in section 2.4. Only `Completed`
   and `Degraded` modules contribute. Failed, skipped and cancelled results
   can still affect the verdict.
2. Look up each `module_id/metric_key` in the selected reference table.
   A missing key appears in `unreferenced_metrics` and contributes no
   category ratio or CV. An omitted metric has no entry to look up.
3. Collect each available CV for an anchored key that contributes to
   Total. The current model excludes Network CVs. Use the **anchor's
   direction** to compute the ratio. A higher-is-better ratio is
   `value / anchor`. A lower-is-better ratio is `anchor / value`.
4. Require positive finite ratios and anchors. A rejected ratio also
   appears in `unreferenced_metrics`. Its CV may already have entered
   stability. Invalid measurement evidence can separately fail validation.

For example, `storage.mixed/latency_fsync.mean` has an anchor of 0.05 ms.
A value of 0.10 ms contributes 0.5. Zero cannot contribute a ratio.

### 2.2 Two weighted geometric means

For each category `c`, let `aᵢ` be the relative weight of contributing
metric `i` and `rᵢ` its ratio. Metrics from all contributing modules in
that category enter **one** weighted mean. There is no intermediate
equal vote per module. The CPU facets use the same formula on their
respective subsets.

```text
A_c = sum of aᵢ in category c
C_c = 1000 × exp(Σ aᵢ ln(rᵢ) / A_c)

W = sum of positive nominal weights w_c of present categories
G = 1000 × exp(Σ w_c ln(C_c / 1000) / W)
```

An empty category is absent. Without a positive-weight category,
`total`, `uncapped_total` and `balance_index` are absent. A network-only
run keeps the route diagnostic and has no local Total. Missing inputs receive
no imputed value. Their absence redistributes weight and can raise or
lower the result. Each category lists its contributing `modules`,
`metric_count` and **nominal** `weight`. Check the actual metric keys too.
Two equally sized sets can describe different work.

The report's **mean weight** is the exponent `w_c / W`. For Compute the
nominal 26% becomes 44.83% with the three Quick categories or 34.21% with
the four local categories in Standard. With only Web present its mean weight is
100%. These shares apply before the stability multiplier and cap. They
cannot allocate final points additively. The dashboard updates them as
categories arrive. A full Standard category count can coexist with failed
modules, an incomplete Deep plan or a Partial verdict.

In `darcbench.score-breakdown/1`, each metric's `category_share` is
its reference weight divided by the sum of usable weights in that category.
Its `mean_weight` is that share times the category's mean weight. A category
with zero weight can still have a score and within-category shares.
The `stability.stability_only` list records any eligible CV without a usable
ratio. `unreferenced` counts all measurements without a usable ratio
in the scored cycle, including those without an anchor. The count excludes
failed, skipped and cancelled attempts. The optional unit comes from a
closed list of known units. An unrecognised unit becomes null.

Each application input has a source, availability and nominal weight.
Its `mean_weight` is null if that input is absent or the application is
withheld. Historical models can have partial category coverage. The
current model requires all named modules. The breakdown is a derived
local report. It leaves the signed card, wire formats and model unchanged.

### 2.3 Stability and the weak-link cap

Let `v` be the unweighted median of available CVs collected in section 2.1.
Let `L` be the lowest score among present categories with positive weight.
Only those categories enter the balance calculation. All three models use
the following defaults.

```text
stability_index      = clamp(1 − v / 0.20, 0, 1)   if v exists, else 0.5
stability_score      = 1000 × stability_index
stability_multiplier = 0.90 + 0.10 × stability_index
uncapped_total       = G × stability_multiplier
total                = min(uncapped_total, 4 × L)
balance_index        = L / unweighted_geometric_mean(category scores)
```

With no available CV the multiplier is 0.95. A median CV of 0.20 or more
gives 0.90. The cap can absorb the entire effect of a stability change.
`weak_link_applied` records a reduction larger than 10⁻⁹ score points.
Balance equals one for a single category as well as for equal categories.
It describes the measured set only.

With no CV the card retains the default stability index 0.5. A measured
median CV of 0.10 yields the same index and multiplier. Distinguish the
two through `median_cv`. The terminal and HTML label the fallback explicitly.
The live score event has no uncapped value, so an observed total at the cap
cannot tell the viewer whether the cap reduced the aggregate. The saved
card and report carry the recorded decision.

Each included CV has one vote, including those of anchored tail metrics.
A category with many metrics can have more influence on the median.
A single erratic subsystem can leave the median unchanged. Warning counts
in `instability_flags` do not multiply the score. The validator's 0.25
rule and module warnings are separate from this continuous penalty.

The [category view](READING-A-REPORT.md) shows the median CV of each
category in the selected cycle. The overall median still pools eligible
metric CVs directly. Consider three CPU series with CVs of 1%, 2% and 3%
and one memory series at 28%. The overall median is 2.5%. The category
medians are 2% and 28%. Their midpoint of 15% plays no part in the
calculation. There is no extra per-category penalty.

### 2.4 Endurance and sustained performance

Endurance repeats CPU, memory and storage on the Quick schedule with fresh
calibration each cycle. The default target is 60 minutes. An explicit
duration of 2 to 1,440 minutes or a custom selection yields a Custom run.
The runner aims for at least two passes, subject to progress and safety
limits. Inspect actual cycles and timestamps.

1. Form the union of module IDs with a completed or degraded result in
   any cycle. A cycle is complete for scoring if it covers that union.
   A module that fails throughout can therefore be missing from every
   complete cycle. Check the requested plan separately.
2. Score categories, facets, stability, composites and Total on the last
   complete cycle. With no complete cycle the scorer falls back to cycle
   zero. A final interrupted attempt can leave usable earlier scores in
   an `Invalid` run.
3. Retention needs at least two complete cycles. From `n` complete cycles
   take the first and last `max(1, floor(n / 3))` in cycle order. For
   two to five cycles each window holds just one cycle.
4. For each module and metric, take the median of available positive finite
   cycle values in each window. Require observations in both windows.
   Divide closing by opening for throughput and opening by closing for
   latency. The scorer uses the first retained direction and includes
   eligible series independently of the anchor table.
5. `retention` is the unweighted geometric mean of the positive finite
   per-metric ratios. `sustained.score = 1000 × min(retention, 1)`.
   Preserve the unclipped ratio, `by_metric`, `cycles` and `scored_cycle`.
   Without a usable pair there is no sustained result.

Retention below 0.95 flags decline. The aggregate can conceal a loss.
In a [synthetic test](experiments/2026-12-15-sustained-diagnostics.md),
one metric falls to 70% while nine hold steady. Overall retention is
`0.7^(1/10) ≈ 96.50%`. Inspect the weakest metric and later observations
in incomplete cycles. Descriptive short-run windows and category medians
in the diagnostic report have no effect on Total. Neither retention nor
within-cycle CV establishes the cause or duration of a change.

### 2.5 Live scores

Each provisional event uses the complete attempts observed so far. The
agent tracks the union of successful module IDs and the most recent cycle
covering that union. A module's first success can invalidate all previous
cycles. The historical fallback in that case is cycle zero until a cycle
covers the new union. Failed attempts stay in the evidence.

The provisional message carries categories, facets and Total. Its
projection needs only the selected cycle. Finalisation recomputes the
full score card and retention from the complete run. All three models
give the same provisional events as recomputing every prefix in the
[regression tests](../crates/darcbench-scoring/tests/model_contracts.rs).
See [the cost experiment](experiments/2026-12-15-event-replay.md#live-score-projections).

## 3. DARC-REF-1

The [reference table](../crates/darcbench-scoring/src/reference.rs)
contains declared targets for this specification. The numbers remain
provisional, including those informed by measurements on other machines.

| Component | Target |
|---|---|
| CPU | 8 physical cores, 16 threads, x86-64-v3, about 3.8 GHz sustained across all cores |
| Memory | 64 GB dual-channel DDR5-4800 ECC |
| Storage | Two PCIe 4.0 NVMe datacenter SSDs, software RAID 1, ext4 with `relatime` |
| Network | Symmetric unmetered 1 Gbit/s |
| OS | Debian 12, kernel 6.1 LTS, performance governor, default mitigations |

### 3.1 Calibration procedure

The [calibration runbook](CALIBRATION-RUNBOOK.md) describes the planned
physical campaign for `dbs/1.0.0`. It remains outstanding.

1. Use three physically distinct reference hosts from at least two vendors.
   Record firmware, microcode, kernel and governor. Keep the build target,
   workload versions and execution conditions consistent.
2. Collect ten full Deep runs per host with at least 30 idle minutes
   between runs. Preserve failures, warnings, signed bundles and coverage.
   Verify signatures, metric evidence and original scores.
3. For each metric take a median over runs per host, then the median of
   those three host medians. Investigate and reject an anchor if the CV
   across host medians exceeds 5%. Repetition within a host does not add
   independent hosts.
4. Preserve the historical models before introducing the measured anchors
   under a new version. Publish the calibration bundles and methodology
   with the calibrated release.

This procedure estimates reference levels. The category weights, CV ceiling,
retention threshold and cap factor remain design choices. Testing their
ability to predict application performance requires independent workload data.

## 4. Category weights, CPU facets and composites

### 4.1 Nominal and effective category weights

The current model has **80 anchors for 11 modules**. Of the 91 catalogued
metrics, five network path metrics and six observed PostgreSQL percentiles
lack anchors. All three development models keep the six PostgreSQL diagnostics
in `unreferenced_metrics` without changing any score. The table counts all
possible anchored keys. Of the 80 anchors, 78 contribute to Total and
two give a separate Network diagnostic. Actual coverage depends on the run.

| Category | Modules | Anchors | Sum of metric weights | Nominal weight | Effective in complete Standard |
|---|---|---:|---:|---:|---:|
| Compute | `cpu.mixed` | 10 | 10.00 | 0.26 | 34.21% |
| Memory | `memory.bandwidth` | 13 | 13.50 | 0.12 | 15.79% |
| Storage | `storage.mixed` | 10 | 11.75 | 0.20 | 26.32% |
| Network | `network.transfer` | 2 | 3.00 | 0 | 0% |
| Web | `web.static`, `php.runtime`, `node.runtime`, `wordpress.site` | 26 | 27.00 | 0.18 | 23.68% |
| Database | `database.oltp`, `database.cache` | 12 | 11.75 | 0.12 | Absent |
| Deployment | `deployment.container` | 7 | 6.75 | 0.04 | Absent |

Standard measures only `web.static` within Web. In full Deep coverage,
each of static web, PHP and Node.js contributes 7.25 of Web's 27 weight
units and WordPress contributes 5.25. A missing PHP module changes the
other shares. Its absence can leave a Web score. PHP, Node.js and
WordPress have no separate category on the card.

| Plan with every listed category present | Categories | W |
|---|---|---:|
| Quick or Endurance | Compute, Memory, Storage | 0.58 |
| Standard | Quick categories, Network diagnostic, Web | 0.76 |
| `standard-local` preset, published as Custom | Quick categories, Web | 0.76 |
| Deep | All seven including Network diagnostic | 0.92 |
| ReadOnly | Compute, Memory | 0.38 |
| WebOnly | Web | 0.18 |

The Standard profile still requests Network and requires that diagnostic
for full coverage. `missing_required_categories` lists absent categories
among Compute, Memory, Storage, Network and Web. With `dbs/0.3.0-dev`,
`total_is_standard` additionally requires the full Standard or Deep plan,
with each expected module completed exactly once in the scored cycle
and all its anchored inputs usable. A failed optional Deep workload
prevents this flag even with five categories present. Missing inputs can
still change the value of a partial Total. Check the flag, module statuses
and independent verdict before comparing totals.

In both historical models the five categories and `Profile::is_standard()`
sufficed for this flag, so a Deep run could satisfy it even after all six
optional modules failed. The original cards retain their recorded meaning.
No value of this flag grants validation or ranking.

### 4.2 CPU and Efficiency

Compute combines five single-thread and five multi-thread rates with
equal weights. The current model reports both facets and sets the legacy
`efficiency_score` to null. The older models returned the geometric mean
of the two facet scores when both were present. With all ten anchored
measurements, that number repeats Compute up to floating-point rounding.

For scaling, use the separate CPU context field `scaling_efficiency`.
With more than one worker this averages the raw paired ratios
`multi / (single × threads)` arithmetically. The facet scores use
different reference rates. Dividing those scores cannot recover this
measure. No score accounts for power use or price.

### 4.3 Workload composites

A current composite is a prediction to investigate. It requires **all**
the named modules in its row. The scorer checks the selected cycle for
one completed attempt per required module, without an error or degraded
status. Every anchored key must occur once and supply a nonempty summary
and a valid positive ratio. The independent validator checks the evidence
for the reported workload version. A missing composite means insufficient
evidence. Never substitute zero or an estimate from other categories.

| Composite | Required modules and relative weights |
|---|---|
| WordPress Hosting | `cpu.mixed` .20, `storage.mixed` .20, `wordpress.site` .55, `memory.bandwidth` .05 |
| Database Server | `storage.mixed` .35, `database.oltp` and `database.cache` together .35, `memory.bandwidth` .20, `cpu.mixed` .10 |
| Static / Media Server | `storage.mixed` .30, `web.static` .20, `cpu.mixed` .10 |
| Build Server | `cpu.mixed` .45, `storage.mixed` .25, `memory.bandwidth` .20, `deployment.container` .10 |
| General Purpose VPS | `cpu.mixed` .30, `memory.bandwidth` .15, `storage.mixed` .25, `web.static` .15 |

Compute a weighted geometric mean of each module's anchored ratios, then
the weighted geometric mean of those module results using the row weights.
Multiply by 1000. The two means each normalise their own weights. The
database share splits in proportion to the existing metric weights
(5.75 for PostgreSQL, 6 for Valkey). Removing the external route leaves
weight sums of .60 for Static and .85 for VPS. Every published composite
has `weight_coverage = 1`. Only Total receives the stability penalty and
weak-link cap.

The isolated WordPress stack already runs PHP and MariaDB. The new
composite assigns the former Web and Database allocations (.30 + .25)
to that stack. Node, the host PHP interpreter and separate database
benchmarks have no effect on this composite. With all other ratios at
one, slowing all five WordPress measurements to one tenth of reference
gives `1000 × 0.1^0.55 ≈ 281.84`. A failed WordPress module withholds
the composite entirely. These weights are provisional and need independent
application data to assess predictive value.

Quick has no complete composite. Standard can support the two local
Static and VPS composites. Neither the PHP nor Node runtime exercises
a commerce application or Next.js. Their individual measurements remain
available and the two corresponding application labels are withheld.

For `dbs/0.1.0-dev` and `dbs/0.2.0-dev`, the
[original weights](../crates/darcbench-scoring/src/model.rs) still apply
to entire categories. Missing categories are omitted, the rest are
renormalised and the minimum weight coverage is .60. Thus a historical
Quick card could give Database Server .65 coverage without a database.
Recompute the original model before deriving a separate local card.

## 5. Worked examples and sensitivity

### 5.1 Synthetic arithmetic

With all ratios equal to 1 and median CV zero, every present category
and Total equal 1000. With the same ratios and median CV 0.40, Total is
900. Multiplying **every performance ratio** by the same positive factor
scales Total by that factor at fixed coverage and stability. Doubling a
latency halves its performance ratio.

For a five-category Standard example, set Storage to 20, the other four
categories to 4000 and the multiplier to 1.

```text
uncapped_total = 4000 × (20 / 4000)^(0.20 / 0.76) ≈ 992.03
balance_index  = 20 / (20 × 4000³)^(1/4)          ≈ 0.01880
total          = min(992.03, 4 × 20)              = 80
```

At fixed coverage and stability, multiplying one ratio by `f` multiplies
the uncapped Total by `f^((aᵢ / A_c) × (w_c / W))`. The exponent is the
logarithmic sensitivity. For an entire category the exponent is `w_c / W`.
If the cap binds throughout and the same category remains uniquely weakest,
Total follows that category proportionally. Other categories then have
zero local influence. Reapply the cap after any change.

In 0.2, multiplying both download rates by ten in Standard multiplied the
uncapped Total by `10^(0.08 / 0.84) ≈ 1.2452`. A sufficiently slow route
could set the cap. In 0.3 the diagnostic follows download rates, while
Total, its stability factor, cap, balance and composites stay unchanged.
Network failure can still affect the verdict and coverage.

### 5.2 SHA-256 scenario

Multiplying **both** SHA-256 rates by seven at fixed CV and otherwise
unchanged inputs multiplies Compute and both facets by
`7^(2/10) ≈ 1.4758`. With all ten CPU keys the uncapped Total changes by
`7^(0.2 × 0.26 / W)`.

| Measured categories | W | Increase in uncapped Total |
|---|---:|---:|
| Quick set | 0.58 | 19.06% |
| Standard set | 0.76 | 14.24% |
| All seven including Network diagnostic | 0.92 | 10.65% |

Seven is a hypothetical factor motivated by the [field observations](FIELD-EVIDENCE.md).
The [CPU implementation](../crates/darcbench-core/src/cpu_mixed.rs)
records feature eligibility in `isa_dispatch`. It does not trace the
selected instruction path. The scenario cannot isolate a causal hardware
effect. At fixed metric weights and coverage a common change of reference
rescales a category for all hosts, leaving its between-host ratio unchanged.
A rescaled category can still change which category limits Total.

### 5.3 Archived evidence

The [six August runs](../corpus/2026-08/) use `dbs/0.1.0-dev` and all
have a `Partial` verdict. Their three Quick runs have `W = 0.58`. Their
three Deep runs have only the five Standard categories, so `W = 0.84`.
The [offline replay](experiments/2026-12-15-adaptive-coverage.md#sha-256-sensitivity-in-the-archived-runs)
applies the hypothetical SHA change to those source cards. The cap stays
inactive. It uses recorded non-CPU category scores and checks 213 sampled
series. Another 27 metrics have only summaries. The exact interval rule
would change 120 historical intervals without changing the medians.

For a separate example, the [signed Deep run beginning 90e392e0](../corpus/2026-08/run_90e392e0cc87c9c5c6dac6d50d38010a.json)
shows how a **model change on the same measurements** affects the result.
The two derived rows use the same file and the same download anchors.
No workload was rerun.

| Model | Network keys scored | Network | Median CV | Total |
|---|---:|---:|---:|---:|
| Original `dbs/0.1.0-dev` | 7 | 2666.06 | 0.4144% | 1185.47 |
| Recomputed `dbs/0.2.0-dev` | 2 | 4452.25 | 0.3054% | 1245.48 |
| Recomputed `dbs/0.3.0-dev` | 2 (diagnostic) | 4452.25 | 0.2736% | 1089.53 |

Using download rates in Mbit/s rounded to three decimals gives a Network
score of `1000 × sqrt((2139.123 / 800) × (6968.522 / 940)) ≈ 4452.25`.
The original card has `total_is_standard = true` despite six failed
modules. In 0.3 the flag is false and WordPress Hosting is absent.
The change in Total reflects both Network and the set of CVs.
These files preserve historical workloads and cannot establish performance
under the RC's newer workload versions.

### 5.4 Check the rendered evidence

On 2026-12-15 an offline rendering check covered the six signed archives
and 265 private guest bundles. A signed failure can contribute retained
measurements. Include those rows. For each raw metric compare the HTML
median, minimum, maximum and available interval endpoints with the
corresponding numbers in the original bundle. Test all pairwise orderings
and count a row once per discrepancy type.

| Display discrepancy in 3,973 rows | Earlier renderer | Shared precision |
|---|---:|---:|
| Any displayed number differed by more than 1% | 72 | 0 |
| Unequal minimum and maximum appeared equal | 21 | 0 |
| Distinct interval bounds appeared equal | 3 | 0 |
| A median inside its interval appeared outside it | 10 | 0 |
| A positive measurement appeared as zero | 0 | 0 |

The earlier renderer at tree `fbdcf4878bfc005c8fc56f8c5c28629d4c470c3b`
used two decimal places for the first three values and three for the
interval. Tree `5c6f5435c6f17ce75625bcdf7b957976dae40155` uses one precision
per row and increases it to preserve distinctions. A synthetic 0.004 ms
case exercises the zero-rounding risk. The revised reports showed the
recorded stability factor on all 217 totals, including ten with no CV.
Original bytes were unchanged. Display precision indicates no extra
measurement accuracy or significance. The [integration check](../scripts/e2e.sh)
repeats the order and relative-error checks on fresh Quick results.

## 6. Comparability rules

[Local comparison](../crates/darcbench-agent/src/index.rs) rereads both
saved bundles and verifies the originals. An invalid signature stops
comparison. Known conflicts give `incomparable`. If no conflict is known,
missing evidence can leave `unknown`. Read `comparable` as agreement on
the recorded conditions. Matching conditions cannot establish statistical
significance or exclude unmeasured contention.

1. Match the scoring model and calibration status.
2. Verify each reference profile against the source model.
3. Match published and workload profiles, duration targets and scheduled
   module sets. Custom results and cycling runs are incomparable. Metric
   rows use cycle zero while cycling scores can use a later cycle.
4. Match workload major versions, signed fingerprints, measured metric
   keys, units, directions and category contributors. Check the full
   version's evidence contract. Missing facts or unusable ratios can
   prevent a decision.
5. Match agent version, build target and signed executable hash. Require release builds, completed
   runs, successful independent checks and completed modules. Degradation,
   excessive variance, missing metadata or a required contribution absent
   from the selected plan prevent a comparable result. The independent
   reasons apply even when every module reported completion.
6. Match the [environment digest](../crates/darcbench-inventory/src/lib.rs).
   It includes execution scope, virtualisation, kernel, CPU, memory,
   storage and link facts. The default `same-host` mode blocks a difference.
   CLI `--scope cross-host` permits differing inventory digests. An absent
   or malformed executable hash leaves a comparison unresolved in either mode.
7. Keep operating systems separate as described in [ADR-0016](adr/0016-client-reference-darc-ref-c1.md).
   This Linux RC checks the target and kernel. It applies no cross-OS
   adjustment.

A pair of Quick runs missing the same required categories can still be
locally comparable. A displayed ratio alone grants no such status. For a
positive measurement the ratio is candidate over baseline when higher
is better, with the operands reversed when lower is better.

## 7. Validation, versioning and rescoring

The agent writes `darcbench.bundle/1` with protocol `darcbench.events/1`.
The current validator is `dbv/0.5.0`. Model, validator, workload, schema
and agent versions have [separate roles](BENCHMARK-MODULE-SPEC.md#version-boundaries).

- Both local and strict checks examine the plan, metric consistency and
  available version-specific evidence. Current repeated series require
  the reconstructed summary. Selected historical versions can use the
  previous approximate interval or omit MAD. An unknown workload contract
  limits verification to available checks and prevents full eligibility.
  Permitted summary-only records must also satisfy
  [arithmetic bounds](BENCHMARK-METHODOLOGY.md#verification-when-observations-are-absent).
  An impossible summary fails even with a valid signature and a matching
  score. These checks leave the scoring formula unchanged.
- Strict verification also checks the Ed25519 signature and recomputes
  the card with `ScoringModel::for_version` using the original model.
  An unknown scoring model, incompatible schema or protocol, failed
  evidence check, bad signature or score mismatch makes the strict result
  `Invalid`. Numeric score comparisons allow
  `|claimed − computed| ≤ 10⁻⁶ × max(1, |computed|)`. Keys, contributor
  lists, counts, flags and presence of optional scores must agree.
- The validator checks eligible series across modules and cycles at a
  bound of 0.25. CV must exceed the bound and, when available, so must
  relative scaled MAD. Relative interval half-width is the fallback,
  then CV alone. Missing CV cannot trigger it. Dispersion metrics, tail
  quantiles and the five diagnostic network metrics without a source
  anchor are exempt from that check. Separate module warnings still apply.
- Fatal conditions take priority, including interruptions. Otherwise
  Custom and ReadOnly yield `Custom`. Missing required categories, failed,
  skipped or degraded modules, excessive variance, missing required
  metadata or a non-release build can yield `Partial`. A clean local
  result can be `Local` before signing. Offline verification reaches at
  most `SelfReported`. Server validation would also require a calibrated
  Standard total and complete comparison evidence.

The current model and `dbs/0.2.0-dev` score only `download.single` and
`download.multi` in Network. Only the current model excludes Network
from Total. The earlier `dbs/0.1.0-dev` model also anchors `ttfb.mean`,
`tcp_connect.mean`, `tcp_connect.jitter`, `tls_handshake.mean` and
`dns_resolve.mean`. Those five keys remain diagnostic in the current
model. The [rescore job](../apps/control-plane/src/job.rs) verifies the
source first and keeps both cards with the source state. The new card
cannot recover observations the producer omitted.

[ADR-0007](adr/0007-scoring-versioning.md) requires a corpus check for
score-preserving patches. Before 1.0 each minor version can introduce
an incompatible aggregation rule. After 1.0 weight or aggregation changes
require a major version. Keep the original and recomputed cards together.
Preserve the 0.1 and 0.2 inputs and formulas when updating any shared code.

## 8. Source and regression map

| Question | Implementation and checks |
|---|---|
| Which anchors and formulas apply? | [Model version and calibration guard](../crates/darcbench-scoring/src/lib.rs), [references](../crates/darcbench-scoring/src/reference.rs) and [model](../crates/darcbench-scoring/src/model.rs) cover directions, weights, contributors, missing inputs, determinism and the cap. |
| How are intervals and samples selected? | [Statistics](../crates/darcbench-protocol/src/stats.rs) checks fixed-size coverage and endpoint selection for sizes 1 through 256. [Harness](../crates/darcbench-core/src/harness.rs) and [evidence tests](../crates/darcbench-report/src/evidence.rs) cover extension decisions and retained samples. |
| Which cycles and tails contribute? | [Cycle scoring](../crates/darcbench-scoring/src/sustained.rs), [diagnostics](../crates/darcbench-report/src/reliability.rs), [storage](../crates/darcbench-modules/src/storage_mixed.rs), [static web](../crates/darcbench-modules/src/web_static.rs) and [OLTP](../crates/darcbench-modules/src/database_oltp.rs) distinguish observed and estimated quantities. |
| Which results can be replayed? | [Profile definitions](../crates/darcbench-protocol/src/run.rs), [plan resolution](../crates/darcbench-agent/src/runner.rs), [validation](../crates/darcbench-report/src/validate.rs) and [batch tests](../apps/control-plane/tests/batch.rs) cover the six original signatures, cards and separate target calculations. |
| What does continuous integration cover? | [CI](../.github/workflows/ci.yml) schedules Linux workspace tests and portable scoring, protocol and core tests on Windows and macOS. The [sampling study](../scripts/study-sampling.py) and [band study](../scripts/study-bands.py) are separate offline analyses. Passing tests cannot establish physical calibration. |
