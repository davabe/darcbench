# Confirmation of CPU and memory calibration probes

15 December 2026. Decision for the local 0.3.0 release candidate.

## Decision and limits

Keep the confirmation rule introduced in CPU 1.2.0 and memory 3.1.0.
It prevents a single pause on a stopping probe from setting the batch
size in the constructed example below. Allow about 8% additional wall
time for the two-module guest experiment. The results do **not** establish
better precision on physical servers. In particular, the Standard CPU
replication is compatible with a practically important increase in
between-run variability.

The [shared search](../../crates/darcbench-core/src/harness.rs) repeats
a stopping probe. A disagreement about crossing the threshold or a ratio
strictly greater than two triggers a third timer and the median. A pair
in agreement uses the mean. Work, sample counts, cancellation checks and
scoring are independent of the reported rate. The signed trace includes
every completed probe for a successful search. The
[verifier](../../crates/darcbench-report/src/evidence/calibration.rs)
checks order, decisions, final work and the minimum elapsed time. A
new comparison fact separates this policy from single-probe results.

## Numerical experiment

Run `python3 -I scripts/study-kernel-calibration.py` for the deterministic
study and the six original August records. The [script](../../scripts/study-kernel-calibration.py)
uses a 200 ms target. Work costing `10 + 5n` ms with a pause only on the
first timer crosses the 50 ms stopping threshold as follows.

| First timer | One probe, count | Confirmation, count | Rate with one probe | Rate with confirmation |
|---|---:|---:|---:|---:|
| 49.9 ms | 33 | 33 | 188.571/s | 188.571/s |
| 50.0 ms | 4 | 34 | 133.333/s | 188.889/s |

The rate shift falls from 29.29% in magnitude to 0.17%, below the planned
5% limit. No rate enters the decision. For each scenario below the same
10,000 draws give setup time uniform over 0–10 ms and log10 cost per unit
uniform over −2 to 1.5. Count ordinary batches shorter than 20 ms after
removing the imposed pause from the timing model. Probe time includes
that pause.

| Pause model | Short, single | Short, confirmed | Mean probe time, single → confirmed |
|---|---:|---:|---:|
| None | 0 | 0 | 137.4 → 209.7 ms |
| First timer +35 ms | 0 | 0 | 162.1 → 256.8 ms |
| First timer +1 s | 9,062 | 0 | 1,008.9 → 1,227.6 ms |
| First three timers +1 s each | 9,062 | 9,062 | 1,008.9 → 2,017.8 ms |
| Correlated one-second stalls | 605 | 573 | 196.4 → 334.9 ms |

The correlated example starts with 5% stall probability, keeps the last
state with probability 0.9 and otherwise redraws. Its reduction of 0.32
percentage points has paired Monte Carlo standard error 0.096 points
under this model. The generator settings are sensitivity cases. No
server incidence rate was estimated. Persistent stalls remain a failure
mode and confirmation itself costs time.

The six signed historical records contain 480 measured CPU and 624
measured memory samples. None lasted less than 20 ms. One memory series
had a median above twice its target. These observations cannot reveal
the missing individual probe times.

## Guest design

One isolated x86-64 Linux guest per cohort, QEMU 8.2.2 multi-threaded
TCG, two vCPUs, 6 GiB RAM, no external network. Emulator affinity was
14–17 on the development host. Other guests and builds ran concurrently.
Each run used private state, UID 1000, preflight and the CPU plus memory
subset. A used CPU 1.1.2 and memory 3.0.1. B used CPU 1.2.0 and memory
3.1.0. The experiment compared whole builds and includes compiler layout,
load and emulator effects. Neither raw differences nor observed rates
isolate a hardware property.

- Pilot with A only, four Quick and two Standard runs.
- First paired cohort, Quick `ABBA BAAB BAAB ABBA`, Standard `ABBA BAAB`.
- Replication in a fresh boot, Quick `BAAB ABBA ABBA BAAB`, Standard
  `BAAB ABBA ABBA BAAB ABBA BAAB BAAB ABBA`.

Each adjacent pair contains both arms. Keep all runs, including degraded
ones. The replication was registered after the first cohort's increase in
CPU dispersion. Its primary check was the Standard CPU change in relative
MAD across runs. An increase of at least one percentage point called for
reconsideration. Other planned checks included median paired wall cost
above 15%, an increase above 0.1 in the median paired duration error or
any additional measurement below 20 ms. These are engineering review
triggers, with no statistical guarantee of equivalence.

## Paired observations

For each metric the duration error is
`abs(log2(median measured ms / target ms))`. Take B minus A by key, the
median within a pair, then the median of the pairs. Wall change is the
median of `100 × (B/A − 1)` across pairs.

| Cohort | Profile | Pairs | Wall A → B, medians | Paired wall change and range | Duration error change |
|---|---|---:|---:|---:|---:|
| First | Quick | 8 | 56.45 → 62.31 s | +8.51% [4.30, 13.88] | −0.01283 |
| First | Standard | 4 | 81.19 → 88.67 s | +9.93% [−0.16, 13.26] | −0.00155 |
| Replication | Quick | 8 | 58.09 → 62.08 s | +7.31% [−30.41, 10.54] | −0.00813 |
| Replication | Standard | 16 | 86.12 → 93.32 s | +7.59% [−31.36, 13.10] | −0.01771 |

Relative MAD here is the unscaled median absolute deviation divided by
the median. For between-run dispersion take each key's published rate
or latency across runs, then the median over ten CPU or thirteen memory
keys. The sensitivity intervals resample adjacent pairs with replacement,
sharing indices across all keys, 4,096 draws from seed 20261215, inclusive
2.5th and 97.5th percentiles. They describe sampling sensitivity in these
boots. Sequential dependence and small samples limit inference.

| Cohort | Workload | A → B across-run MAD | Change in points | Paired resampling range |
|---|---|---:|---:|---:|
| First | Quick CPU | 1.08 → 2.32% | +1.24 | [−0.63, 2.17] |
| First | Quick memory | 2.59 → 3.20% | +0.61 | [−1.32, 1.20] |
| First | Standard CPU | 0.87 → 3.74% | +2.87 | [−2.72, 3.49] |
| First | Standard memory | 1.74 → 1.74% | −0.001 | [−4.52, 1.09] |
| Replication | Quick CPU | 2.28 → 1.16% | −1.12 | [−2.62, 0.98] |
| Replication | Quick memory | 1.63 → 2.17% | +0.54 | [−1.20, 4.63] |
| Replication | Standard CPU | 2.20 → 2.75% | +0.55 | [−2.06, 2.25] |
| Replication | Standard memory | 3.24 → 2.53% | −0.71 | [−1.68, 0.98] |

Leaving out one replication pair at a time gave Standard CPU changes
from −0.21 to +1.22 points. The point estimate missed the review trigger,
but plausible changes include it. Quick CPU raw rates shifted substantially
in the first cohort, median over keys +11.20% versus +4.96% on replication.
This argues against generalizing a speed difference.

Replication details for each arm follow. Low and high count series with
a measured median below half or above twice the targeted duration. The
within-run MAD column takes the median across individual series.

| Profile | Series per arm | Low A → B | High A → B | Within-run MAD A → B | Extensions A → B |
|---|---:|---:|---:|---:|---:|
| Quick CPU | 80 | 5 → 5 | 0 → 0 | 0.60 → 0.64% | 0 → 0 |
| Quick memory | 104 | 14 → 3 | 1 → 0 | 0.73 → 0.78% | 0 → 0 |
| Standard CPU | 160 | 28 → 22 | 0 → 0 | 0.90 → 0.81% | 1 → 3 |
| Standard memory | 208 | 16 → 0 | 2 → 0 | 0.89 → 0.68% | 1 → 0 |

Neither cohort produced a measured sample below 20 ms. One Quick memory
median reached 16.33 times its target in A. Standard memory still had
32 series per arm with a one-pass batch. These observations do not
justify a blanket two-pass minimum. Standard B retained 1,403 timers
including 66 disputed batches, with 10.03 s median probe time per run.
The two arms used 207,130 and 207,056 KiB median peak RSS respectively.

## Reproduction

The private originals comprise 78 signed bundles with their event logs,
resources and verification results. All signatures, evidence checks,
event streams and source scores passed. The three cohorts contain 382,
1,608 and 3,846 telemetry observations. The extra inputs are intentionally
local. After independently verifying the originals, use the study script
with `--pilot`, `--paired` and `--replication` pointing to their respective
directories. Each contains `cal-NN-profile-arm/bundle.json` and
`resources.json` with a zero-based index and lower-case names. The
[study](../../scripts/study-kernel-calibration.py) emits every key, the
full set of sensitivity results and resource summaries.

| Input | SHA-256 |
|---|---|
| A | `2c0d45a1c78086c0aa7579fd8302a748c16fbe62581d2ce3b3842fb73f497073` |
| First B | `4f9c5d40bc6c3bb1af57f846f1a0a0dd2b86558a2264f66c54c0fa100a71c8ba` |
| Replication B | `948179638644d168dd0cc44545ef2d4ce6ae590b3a93513f1ada619ab24107f3` |
| Initial plan | `6c112d462e88e0774be9fd4d51fdc93d985223ba2192c5a9fc05696b6b678aec` |
| Replication plan | `642805112a0ed06b5500acc346bfb7f7c5d0872d261ba009303fc31be88d9a78` |
