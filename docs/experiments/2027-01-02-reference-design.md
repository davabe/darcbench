# What can three reference hosts establish?

2 January 2027. Design review for [DARC-REF-1](../CALIBRATION-RUNBOOK.md).
All examples below are synthetic. They exercise the screening rule and
leave the reference values, workload, score and publication status unchanged.

## Decision

Keep the declared screen. Give each host one vote, use all ten eligible
runs on each host and flag any between-host sample CV above 5%. A pass
answers a narrow question about the observed host medians. It leaves the
representativeness of the machines, the choice of reference and whether
to publish open for review.

Name the unit of observation before making a claim.

| Question | Unit | A useful control |
| --- | --- | --- |
| How much do repetitions vary? | One timed repetition with fixed work | Inspect the ordered measurements and the warm-ups separately. |
| Does the rate drift while the process remains alive? | A complete interval of cycles | Compare equal-length windows, show tails and repeat with a shifted start. |
| Does restarting change the result on one host? | A new run | Record the idle interval, external activity and the exact executable. |
| Would a second build behave the same? | A distinct reviewed binary on the same machine | Use a separate experiment with an identical workload and interleaved order. |
| Would another machine agree? | A separately identified physical host | Record how hosts were selected, including shared infrastructure. |
| How much does the provider mix matter? | A provider group declared before collection | Show the host counts and the results under alternative grouping. |

A run ID identifies an attempt. Establish machine identity and provider
mapping through the provisioning records. Repeating a run on one box
cannot reveal variation across machines. Likewise, combining hosts with
different builds confounds hardware and build effects.

## Two ways a small CV can mislead

**The sample can miss an entire group.** Suppose hosts independently have
a true level of either 90 or 110 with equal probability, regardless of
provider. Assume each run returns that host's level exactly. The population
mean is 100 and its standard deviation is 10. With three hosts there are
eight equally likely ordered samples. Two put all three hosts on one
level. In both the observed CV is zero, the candidate is ten units off the
population median midpoint, and omitting any one run leaves the result
unchanged. All six mixed samples exceed 5%. Even an unlimited number of
extra repetitions on those same hosts leaves the two cases unresolved.

This one-in-four result belongs to that constructed distribution. It gives
no probability of error for a real campaign. The midpoint is specified
here because every number from 90 to 110 is a population median in this
two-point example.

**One provider can dominate.** Suppose nine hosts from one provider
measure 100 and one host from another measures 115 on every run.
The host median is 100. The sample CV is about 4.67% and the campaign
passes this check. The median of the two provider medians is 107.5.
Dropping the larger group would leave 115 and dropping the smaller one
would leave 100. Both reduced designs fail the provider requirement.

Review the host selection and any common causes of variation. An alternate
grouping can change the answer even when every host is perfectly
repeatable. No grouping can authenticate the operator's labels or separate
a provider from its hardware, site, power policy or maintenance schedule.

Run this from the source root with Python 3.11 or later. It takes no
measurements and uses the same functions as the screening tool.

```sh
python3 -IB - <<'PY'
from itertools import product
import runpy

screen = runpy.run_path("scripts/calibration.py")
cv = screen["cv"]
grouping = screen["vendor_sensitivity"]
samples = list(product((90, 110), repeat=3))
passing = [r for r in samples if cv(r) <= screen["LIMIT"]]
print(passing)  # [(90, 90, 90), (110, 110, 110)]

hosts = dict(enumerate([100] * 9 + [115]))
vendors = {h: "a" if h < 9 else "b" for h in hosts}
print(round(100 * cv(hosts.values()), 2))  # 4.67
print(grouping(hosts, vendors))
PY
```

## What to record next

1. **Before provisioning**, state the population and the decision. List
   the planned hosts per provider, how they are chosen, the minimum change
   that would matter, and the fixed stopping rule. Lock versions, weights
   and exclusions. A convenience sample supports a description of those hosts.
2. **Before running**, preserve the attempt order, executable hashes and
   environment controls. Log failed and delayed attempts as well as
   successes. Keep the single approved build for the reference campaign.
   For a separate two-build diagnostic, predeclare short blocks, balance
   which build goes first, randomise the order of blocks and keep the
   assignment. Compare like plans within one host and one block.
3. **Before interpreting**, inspect warm-ups, elapsed times, selected
   work and time order. Look for persistent shifts and missing evidence.
   Record ranges within each host, the host medians, sample CV, provider
   groups and all sensitivity results. Expand the next independent
   campaign at the level with material uncertainty. Do not add just enough
   hosts or runs to obtain a pass.
4. **Before publishing**, distinguish the observed difference from the
   magnitude that matters in practice. For population claims, justify
   the sampling design and uncertainty procedure at the actual unit of
   replication. Repeated windows share a host. A leave-one-out range has
   no confidence level. A passing screen supplies no confidence interval
   for a score or for a future host.

## Evidence behind the design

The following are primary research papers reviewed on 2 January 2027.
Each informs a control. None sets DARCBench's thresholds.

- Kalibera and Jones, [Rigorous Benchmarking in Reasonable Time](https://kar.kent.ac.uk/33611/45/p63-kaliber.pdf),
  ISMM 2013. Their treatment of variation across builds, executions and
  iterations motivates spending the repetition budget where uncertainty
  arises. Their model does not prescribe ten runs for this workload.
- Mytkowicz et al., [Producing Wrong Data Without Doing Anything Obviously Wrong!](https://sape.inf.usi.ch/publications/asplos09.html),
  ASPLOS 2009. Link order and the process environment could bias a
  comparison. Record the binary and inspect [code placement](2026-12-30-build-sensitivity.md)
  before assigning a difference to a source edit.
- Abedi and Brecht, [Conducting Repeatable Experiments in Highly Variable Cloud Computing Environments](https://cs.uwaterloo.ca/~brecht/courses/854-Experimental-Performance-Evaluation-2017/readings/f17/repeatable-cloud-icpe-2017.pdf),
  ICPE 2017. Interleaved trials helped separate alternatives from time
  effects in their cloud traces. A fixed ABBA sequence alone supplies
  neither random assignment nor protection from every periodic effect.
- Barrett et al., [Virtual Machine Warmup Blows Hot and Cold](https://soft-dev.org/pubs/html/barrett_bolz-tereick_killick_mount_tratt__virtual_machine_warmup_blows_hot_and_cold_v6/),
  OOPSLA 2017. Their observations on JIT runtimes motivate checking
  the time series before claiming steady state. They cannot establish
  the warm-up behaviour of DARCBench's native kernels.
- Maricq et al., [Taming Performance Variability](https://www.usenix.org/conference/osdi18/presentation/maricq),
  OSDI 2018. Their multi-server study distinguishes changes over time
  from differences across machines. It provides no calibration anchors
  for the reference class.
