# Field evidence

The [August archive](../corpus/2026-08/) contains six signed runs, one
Quick and one Deep per host, all using `dbs/0.1.0-dev`. Sections 2026-08
and 2026-08b discuss those runs. Section 2026-08c records later development
observations whose raw bundles are outside the public archive. The
[offline network check](#rechecking-the-archived-downloads) below uses only
the six public originals. Interpret model and eligibility claims in the
context of the version discussed in each section.

See the [score definitions](SCORING-SYSTEM.md) and the
[calibration runbook](CALIBRATION-RUNBOOK.md) for the current policy.

## 2026-12 release candidate

The next [field study](FIELD-STUDY.md) requires at least five physical
Linux machines and five supervised CPU and RAM runs per machine. It has
not been conducted on the candidate. Historical archive entries and
virtual guests cannot fill those slots.

An isolated two-vCPU guest rehearsed one Standard-parameter subset under a
1 GiB memory cgroup. It used `cpu.mixed@1.2.1` and
`memory.bandwidth@3.1.2`, with no external traffic or workload storage.
The run completed in 92.261 seconds, retained 46 warm-ups and 161 measured
samples across 23 metrics and produced 326 events. No metric extended.
Independent verification reproduced the signature check, score card and
telemetry. The rehearsal exercises data integrity. It cannot establish
the effect of adaptive sampling or physical throughput.

| Question | Evidence and remaining limit |
| --- | --- |
| Can a small sample conceal a second performance band? | [Sampling coverage](experiments/2026-12-15-adaptive-coverage.md) and [band sensitivity](experiments/2026-12-15-band-sensitivity.md) quantify estimator behaviour. Field replication remains open. |
| Is a larger pass floor justified? | The [paired kernel trial](experiments/2026-12-15-memory-kernel.md) increased duration without a clear primary CV benefit. [Worker lifetime](experiments/2026-12-15-memory-workers.md) affected both rate and dispersion. |
| Can the fixed buffer plan survive a drop in headroom? | [Eight controlled guest runs](experiments/2026-12-15-memory-reserve.md) exposed a v3 replay mismatch and exercised both v4 completion and cancellation. Start the physical series with v4. |
| Does the result identify its storage path? | [Fixture limits, tail ranks and mirror evidence](experiments/2026-12-15-storage-evidence.md) include a missing-member negative control. Device identity is logical. |
| What can explain a decline? | [Endurance diagnostics](experiments/2026-12-15-sustained-diagnostics.md) retain changes in work and conditions. [Counter evidence](experiments/2026-12-15-telemetry-counters.md) describes observability gaps. Causation needs a controlled follow-up. |
| Does the reported rate describe the server? | [Web latency windows](experiments/2026-12-15-web-latency.md) disclose achieved request rate. [Transport checks](experiments/2026-12-15-network-transport.md) separate paths. Neither removes local client or route sensitivity. |
| Can partial and failed trials be audited? | [Event reconstruction](experiments/2026-12-15-event-replay.md), [source checks](experiments/2026-12-15-bundle-input.md) and [container storage trials](experiments/2026-12-15-container-storage.md) preserve failure evidence. |

The storage update was replayed against 397 private bundle/log pairs.
These comprise 331 current completions, 40 cancellations, 24 failures and
two legacy completions. All matched the expected verification outcomes.
The six public August bundles are checked separately against their original
model. The counts describe regressions, not independent performance trials.

## Corpus 2026-08 — three hosts, `quick` profile

Three bare-metal hosts, one `quick` run each, all from the same static musl
binary (`sha256:2e8308c5…e248a`), so `build_target` and `agent_build_hash`
are identical across the three and the numbers are comparable to each other.

| | H1 | H2 | H3 |
|---|---|---|---|
| CPU | Xeon E-2274G, 4c/8t, 4.9 GHz boost | Xeon E5-1620 v2, 4c/8t, 3.9 GHz | 2 × Xeon E5-2699 v3, 36c/72t, 3.6 GHz |
| Released | 2019 | 2013 | 2014 |
| Memory | 64 GiB | 32 GiB | 32 GiB, 2 NUMA nodes |
| Storage | 2 × Samsung MZQLB960 NVMe, md RAID | Intel S3500 SATA SSD | TME38MB256 NVMe |
| OS | Ubuntu 24.04, k6.8 | Ubuntu 26.04, k7.0 | Ubuntu 24.04, k6.8 |
| Governor | `performance` | `schedutil` | `performance` |
| load1 at start | 0.00 | 1.46 | 1.12 |
| Board DMI | ASRock Rack E3C246D4U2-2T | Supermicro X9SRE | `Default string` |

**This is not a calibration set, and none of it is used as one.** The runbook
asks for three hosts of one specification, ten `deep` runs each. This is three
different machine classes, one `quick` run each. It cannot produce a per-host
median, it measures three of five categories, and its hosts are eleven years
apart. Nothing below changes an anchor value.

What it can do is what a heterogeneous corpus is *better* at than a
same-specification one: it separates properties of the scoring model from
properties of a machine, because a defect that appears identically on a 2013
Sandy Bridge-EP and a 2019 Coffee Lake and a dual-socket Haswell is not a
property of any of them.

### What it proved

Every bundle verified on a machine that did not produce it: signature valid,
scores recomputed from raw metrics, verdict reproduced. Three hosts, two of
them not the author's, an inventory the verifier had never seen. The
end-to-end chain — collect, measure, score, canonicalise, sign, transport,
verify — works on foreign hardware.

The facet split is doing its job. H1, the 4.9 GHz quad, scores single-core 854
and multi-core 265. H3, the 72-thread dual socket, scores 577 and 816. A single
total would have called these machines nearly equal — 721 against 732 — which
they are not for any actual workload. The facets say why.

`latency_fsync.mean` discriminates exactly what it was built to discriminate:
0.021 ms on H1's enterprise NVMe with power-loss protection, 0.098 ms on H2's
SATA SSD, 0.908 ms on H3's consumer NVMe. A 44× spread on the one storage
metric that cannot be faked by a cache.

`direct_io: true` on all three. The storage figures are device figures.

### What it disproved

#### 1. The reference anchors are not merely uncalibrated, they are incoherent

If the anchors were coherent, a host's measured/anchor ratios would cluster:
one number saying how much faster or slower than DARC-REF-1 that machine is.
They do not. Within a single host the ratios span **76×, 94× and 20×**.

Dividing each ratio by its own host's median isolates the anchor from the
machine. A metric that agrees with the rest of its host reads 1.00:

| metric | H1 | H2 | H3 | geo-mean |
|---|---|---|---|---|
| `cpu.mixed/crypto_sha256.multi` | 0.06 | 0.06 | 0.21 | **0.09** |
| `cpu.mixed/crypto_sha256.single` | 0.21 | 0.26 | 0.13 | **0.19** |
| `cpu.mixed/compress_deflate.multi` | 0.16 | 0.17 | 0.58 | **0.25** |
| `cpu.mixed/compress_deflate.single` | 0.41 | 0.54 | 0.25 | **0.38** |
| `storage.mixed/sequential_read.qd1` | 0.60 | 0.25 | 0.69 | 0.47 |
| … 19 metrics between 0.6 and 1.5 … | | | | |
| `storage.mixed/random_write_4k.qd1` | 2.78 | 2.35 | 2.32 | **2.48** |
| `cpu.mixed/float_matmul.single` | 3.08 | 3.68 | 1.75 | **2.71** |
| `cpu.mixed/integer_sort.single` | 4.65 | 5.78 | 2.50 | **4.06** |

The extremes agree across three unrelated machines, which is what makes this a
statement about the anchors rather than about the hardware. `crypto_sha256.multi`
and `integer_sort.single` are **45× apart in relative error**, so the Compute
score today is dominated by whichever anchor happens to be most wrong.

Most of this is the ordinary uncalibrated gap and calibration fixes it. One
part is not — see below.

#### 2. `crypto_sha256` is substantially an instruction-set detector

The `crypto_sha256.single` anchor is 1900 MiB/s. The three hosts measured 289,
192 and 206 MiB/s. None of them reports `sha_ni`; DARC-REF-1's Ryzen 7 7700
has it, and `sha2` dispatches to the hardware path when it is present.

So the ~7× gap is not a calibration error and **re-measuring the anchor on real
DARC-REF-1 hardware will not close it** — the reference has the instruction
too. It lands as a flat ~7× penalty on every pre-Ice-Lake Intel part, inside a
metric weighted like any other, in a category weighted 0.26.

This is a real property of the silicon and it is scored as measured. What was
wrong is that nothing in the bundle said which path had run, so a reader could
not distinguish a slow CPU from a CPU missing one instruction. `cpu.mixed` now
records `isa_dispatch` in its context and warns when the extensions are absent.

Whether one instruction should carry that much of Compute is a question about
the metric's weight, and it is on the roadmap as one. It is not a question the
calibration run answers.

#### 3. A tail quantile was making healthy runs unrankable

H2's `storage.mixed` came back `ExcessiveVariance`, and `ExcessiveVariance`
means `Partial`, and `Partial` is not rankable. The metric responsible was
`latency_write_4k.p99`, which varied 65% between repetitions — while every
throughput metric in the same module held within 4.4%.

A p99 is estimated from the slowest 1% of a finite sample: a handful of
operations decide it, and it moves between repetitions on a machine behaving
perfectly. Its coefficient of variation is not evidence about the machine,
which is the only thing the validator's bound is entitled to conclude from it.
The module knew this and never judged the metric; the validator applied a
blanket bound to everything and did.

This is the same defect as `tcp_connect.jitter`, in a second place, for a
different underlying reason — so the fix is a second declared property,
`tail_quantile`, and one function in the validator that decides exemption, so
the next such metric is added beside its reasoning rather than as another
clause. `storage.mixed` now remarks on an erratic tail informationally, which
keeps the observation without disqualifying the device. An erratic write tail
is worth knowing about precisely on the tired hardware this would have refused
to rank.

The three bundles above still report the old verdict when re-verified, and
correctly so: the exemption is a property the producing module declares, and a
bundle written before the property existed does not declare it. A re-run
produces the corrected verdict.

#### 4. Signatures froze the metric schema, and nobody had said so

Signature verification re-serialises the *parsed* bundle and compares canonical
bytes. Any field that always appears therefore changes the canonical form of
every bundle written before it existed and invalidates every signature already
issued — silently, at the moment the field is added.

Before this corpus there were no bundles in the field and the constraint was
invisible. There are now. `tail_quantile` is declared
`skip_serializing_if = "std::ops::Not::not"` for that reason, which is why all
three bundles still verify against the binary that added it, and a test in
`darcbench-protocol` pins the property so the next added field cannot quietly
break it.

### What it left open

**A `quick` run is `Partial` by construction.** `Quick` deliberately omits
`network.transfer` — it is the first thing anyone runs on a machine they are
evaluating, and keeping it egress-free is a deliberate choice — and it does not
include `web.static`. Both are required categories, so all three runs are
`Partial` and none is rankable. That is honest, and it is also the entire
first-run experience for a project whose point is a public leaderboard. Whether
there should be an egress-free rankable profile is a design question this
corpus raises and does not answer.

**Nothing gates the governor or pre-existing load.** H2 ran with `schedutil`
and load1 1.46 — the exact conditions the runbook forbids — and both facts are
faithfully recorded in the bundle while nothing acts on either. Its scores are
depressed by an unknown amount that no reader can separate from the hardware.
Preflight warns above `BUSY_LOAD_PER_CPU`; 1.46 across 8 CPUs is below it, and
the governor is not checked at all.

**`scope: unknown` on a bare-metal host.** H3's DMI reads `Default string`, a
placeholder DARCBench correctly refuses to treat as identification, so it
declines to call the machine bare metal. That is the right call for an
unattested field. Whether `unknown` should be rankable, and on what evidence, is
open.

**Thin calibration on the largest host.** H3's `memory.bandwidth` sized
`random_read.single` at 1 pass per repetition and `triad.multi` at 5, against
7 and 45 on H1. A repetition with a single pass has no internal averaging, and
H3 is also the host whose `memory.bandwidth` tripped the variance bound. A
minimum-passes floor is worth investigating.

---

## Corpus 2026-08b — the same three hosts, `deep` profile

The same three machines, `deep` instead of `quick`, run as an ordinary user
rather than root. All three completed, ~5 minutes each, and all three verified.

The important structural difference: **all five required categories were
measured**, so `total_is_standard` is true and
`missing_required_categories` is empty. These are the first runs that produce
a standard total. They are still not rankable, for reasons below that are
about the suite rather than the hardware.

| | H1 E-2274G | H2 E5-1620 v2 | H3 2×E5-2699 v3 |
|---|---|---|---|
| Total | 1185 | 649 | 1146 |
| Compute | 474 | 340 | 716 |
| Memory | 842 | 534 | 616 |
| Storage | 1184 | 417 | 978 |
| Network | 2666 | 1135 | 486 |
| Web | 3951 | 2496 | 6400 |
| single-core facet | 853 | 582 | 570 |
| multi-core facet | 263 | 198 | 900 |
| balance index | 0.34 | 0.46 | 0.46 |

### What it disproved

#### 5. `network.transfer` disqualified every run it completed

All three hosts came back `Partial` with the same two reasons, and one of them
was the module failing itself for succeeding.

`download_bytes` deliberately sizes every transfer so the whole run fits
*exactly* inside the 512 MiB ceiling — that is what stops a fast link pulling
more from a third party than a slow one. The module then warned on
`budget.exhausted()`, which is `spent() >= ceiling`, with the text "some
measurements were cut short". Measured on all three hosts: `bytes_spent` equal
to `ceiling_bytes` **to the byte**, all seven metrics present, nothing skipped.

`ValidationFailed` degrades a module, a degraded module makes the run
`Partial`, and `Partial` is not rankable. `network.transfer` is in both `deep`
and `standard`, so **no profile could produce a rankable result at all** — the
quick corpus could not see this because `Quick` omits the module.

The warning now fires only when the ceiling actually stopped a shape from being
measured, which each affected metric already reported by name. The volume that
crossed the wire is disclosed in `context.transfer`, where it always belonged.

Verified against the reproduced condition rather than the unit test alone: a
`deep` run after the fix reported `bytes_spent` 536870912 against a
`ceiling_bytes` of 536870912 — the same exact exhaustion — and the warning did
not fire.

That leaves `ttfb.mean` as the **only** thing between a `standard` or `deep`
run and rankability, and it is marginal rather than reliable: the same machine
produced a `standard` run with `network.transfer` completed and no warnings at
all, then a `deep` run at exactly 30.0% against the 30% bound. Whether a run is
rankable currently turns on whether one request to a public CDN stalled. See
the open question below.

#### 6. The agent created a scratch directory its own check refused

`node.runtime` failed on H2 — a host with Node.js installed — with "the scratch
directory `/home/ubuntu/.local/state/darcbench/scratch` is group-writable (mode
775)".

Nobody made it 775. `create_dir_all` applies the process umask, Ubuntu ships
002 for a user with a private group, and the security check immediately below
the creation refused what the creation had just produced. The check is right —
whoever can write that directory chooses what the interpreter executes — so the
fix is on the creation side: `DirBuilder` with an explicit `0700`, which the
umask cannot loosen.

A pre-existing scratch from an older agent is still refused rather than
repaired. Tightening the mode would close the window from now on but says
nothing about what was planted while it stood open, and an interpreter reads
more from its working directory than the one script that function writes. The
refusal now names the command that clears it.

#### 7. The Web anchors are uniformly 3–6× too low

With Web and Network measured for the first time, the anchor-coherence table
extends to all five categories. Host medians are sane — 0.92×, 0.53× and 0.90×
of DARC-REF-1, which is about right for a 2019 quad, a 2013 quad and a 2014
dual-socket. The spread within each host is 171×, 73× and 136×.

| metric | H1 | H2 | H3 | geo-mean |
|---|---|---|---|---|
| `cpu.mixed/crypto_sha256.multi` | 0.05 | 0.06 | 0.19 | **0.08** |
| `cpu.mixed/crypto_sha256.single` | 0.17 | 0.22 | 0.12 | **0.16** |
| `cpu.mixed/compress_deflate.multi` | 0.12 | 0.17 | 0.56 | **0.22** |
| `cpu.mixed/compress_deflate.single` | 0.31 | 0.39 | 0.24 | **0.31** |
| … 24 metrics between 0.39 and 2.3 … | | | | |
| `web.static/requests.small_keepalive` | 1.80 | 1.95 | 8.67 | **3.13** |
| `cpu.mixed/integer_sort.single` | 3.60 | 4.19 | 2.40 | **3.31** |
| `web.static/connections.tls` | 4.32 | 4.35 | 4.58 | **4.42** |
| `web.static/throughput.medium` | 2.91 | 3.17 | 12.60 | **4.88** |
| `web.static/throughput.large` | 3.77 | 4.07 | 16.46 | **6.33** |

`connections.tls` is the cleanest signal in the corpus: 4.32, 4.35, 4.58 on
three unrelated machines. Agreement that tight across a decade of hardware is
not three machines behaving alike, it is one anchor being about 4.4× too low.

`throughput.large` and `throughput.medium` disagree between hosts as well as
with the anchor — 3.77 and 16.46 — which is the loopback-memcpy shape already
recorded under "known conditions" in the runbook. They need the metric looked
at, not just the anchor moved.

The whole Web module reading 3–6× high explains Web scoring 2496–6400 against a
1000 reference on machines that are otherwise at 0.5–0.9× of it.

**No anchor value is changed on this evidence either.** Three `deep` runs, one
per machine class, is still not a calibration set. What this buys is a ranked
list of which anchors to check first and what to expect.

### What it left open

**A tail dominates `ttfb.mean`, and the stability check was not robust to it.**
*Half of this is now fixed — see "Stability asks the wrong question" below. The
half that remains is not a statistics problem.*
All three hosts exceeded the 30% bound — 53%, 79%, 79%. The distributions are
tight with one long-tailed exception: H3 ran 46–61 ms with a single 271 ms
repetition out of eleven; H2 32–45 ms with a single 201 ms. The module's own
MAD detector flags those samples, and the metric's reported *value* is the
median, which is robust. Its *stability verdict* is a mean-based coefficient of
variation, which is not — so one slow repetition out of eleven, on a public
CDN, degrades the module. Whether a robust dispersion measure should judge a
robustly-estimated metric is a decision that changes which runs are rankable
and what `median_cv` feeds into `stability_multiplier`, so it is on the roadmap
rather than changed here.

**`web.static` loopback bounds.** Two of three hosts exceeded the module's 20%
bound on a loopback HTTP measurement — `throughput.medium` at 23%,
`connections.plaintext` at 26%. Same question as above, different subsystem.

**Six of eleven modules need software the host may not have.** `php.runtime`,
`node.runtime`, `database.oltp`, `database.cache`, `wordpress.site` and
`deployment.container` all failed on all three hosts for want of PHP, Node or a
container runtime. That is the modules being honest rather than a defect — but
it means a `deep` run on a bare host measures five modules and reports six
failures, and a failed module makes the run `Partial`. The runbook now lists
the prerequisites.

`standard` already answers most of this: it is `cpu.mixed`,
`memory.bandwidth`, `storage.mixed`, `network.transfer` and `web.static` — the
five required categories and nothing else — and it omits the interpreter
modules deliberately, so that a machine without PHP is not told its missing PHP
is a fault. It is the rankable profile for a bare server. What remains is that
the calibration runbook asks for `deep`, which on an unprovisioned host reports
six failures for software nobody promised.

#### 8. Stability asked a different question than the metric answered

Every metric reports its **median**. Every stability check judged it by the
**coefficient of variation**, which is `stddev / mean`. Those are not the same
question, and on a distribution with a tail they disagree violently.

`storage.mixed/latency_read_4k.p99` on H2 is the clearest case: eleven
repetitions, two of them slow, a CV of **137%** — and a median determined to
within **5.3%**. The run was downgraded to `Partial`, and therefore made
unrankable, on the strength of the 137%, while the number it actually publishes
was solid to a twentieth.

`Summary::is_unstable` now requires **both** to agree: the spread is wide *and*
the robust spread agrees it is wide. The robust half is the **median absolute
deviation**, scaled by 1.4826 so that it estimates a standard deviation for
clean data and can therefore be judged by the same bound as the CV, with no
second threshold to keep in step. On a steady metric the two agree and nothing
changes; they diverge exactly when there is an outlier.

The first attempt used `ci95`, the non-parametric interval for the median that
`Summary` already carried, and that was a poor choice at the sample counts the
profiles actually use. `median_ci95` trims `floor(n/2 - 0.98·√n)` from each
end, which is **zero at n = 6 and n = 7** — so for a `standard` run the interval
spans min to max, is wider than the CV, and clears nothing, and a `quick` run's
five repetitions get no interval at all. It only begins trimming at n = 8. The
four metrics it cleared were all from `deep` runs, which is the only profile it
ever helped. The MAD needs three samples, so it works for every profile.

That historical approximation was subsequently replaced with exact binomial
tail selection. The change corrects fixed-sample coverage (the approximation
covered only 93.457% at n = 11), but does not make the interval a better
stability statistic; the MAD remains the primary robust spread measure. For an
adaptively extended metric the interval is descriptive because its coverage
under the stopping rule has not yet been established.

Replayed over this corpus, with each module's own bound:

| | flagged |
|---|---|
| before | 16 |
| after | 12 |
| cleared | 4 |
| newly flagged | **0** |

| cleared metric | CV | rel. CI | bound |
|---|---|---|---|
| `storage.mixed/latency_read_4k.p99` | 137.4% | **5.3%** | 20% |
| `network.transfer/ttfb.mean` (H3) | 78.5% | **13.6%** | 30% |
| `memory.bandwidth/sequential_write.multi` | 36.3% | **10.2%** | 15% |
| `web.static/throughput.medium` | 22.9% | **1.7%** | 20% |

Those figures are the interval version, and every metric it cleared came from a
`deep` run. Replayed with the MAD over five runs on a second host — two `quick`,
two `standard`, one `deep` — it clears **7 of 10**, and the cases it clears at
the smaller sample counts are the stark ones:

| cleared metric | profile | n | CV | rel. MAD |
|---|---|---|---|---|
| `memory.bandwidth/triad.single` | standard | 7 | 36.0% | **0.3%** |
| `memory.bandwidth/sequential_copy.single` | standard | 7 | 18.9% | **0.9%** |
| `storage.mixed/random_write_4k.qd16` | standard | 7 | 20.7% | **2.3%** |
| `storage.mixed/random_write_4k.qd1` | standard | 7 | 25.9% | **4.1%** |
| `memory.bandwidth/sequential_read.multi` | quick | 5 | 21.7% | **3.1%** |
| `memory.bandwidth/random_read.multi` | quick | 5 | 15.6% | **4.7%** |
| `memory.bandwidth/triad.multi` | quick | 5 | 23.2% | **13.9%** |

`triad.single` is the shape in miniature: one wild repetition out of seven,
around a median the other six agree on to within a third of a percent, and the
run was unrankable for it.

The three it does not clear are the ones that should not be cleared —
`memory.bandwidth/sequential_write.multi` and `latency_random.single` on a host
under load, both with a relative MAD of 19–22%, and `ttfb.mean`.

Never flagging anything the CV bound did not is the property that made it safe
to apply to eight modules and the validator in one change, and a test sweeps
the parameter space to assert it rather than trusting the argument.

### What it left open

**TTFB over the public internet is not reproducible to 30%, and that is not a
statistics problem.** The rule above clears H3's `ttfb.mean`, where one
repetition was slow. It does not clear H1's or H2's, and it should not: on H1
the samples run 29–129 ms with *no* flagged outlier and a median determined only
to within 56%. The whole distribution is wide. That is a true description of
what a request to a third-party CDN costs from that host, and it is genuinely
not comparable between machines.

So `network.transfer` still degrades on two of three hosts, and `deep` and
`standard` both contain it. **Rankability is still blocked**, now for an honest
reason rather than a defect.

The remaining choice is not which statistic to use. It is whether latency to
somebody else's network is a *comparable* measurement at all, or a diagnostic
one that should be reported without bearing on the verdict — the way
`tcp_connect.jitter` already is. `ttfb.mean` is anchored and scored today, so
this is a scoring-model decision and it is on the roadmap as one. Raising the
bound until the three hosts pass would be fitting a threshold to three
measurements, which is what calibration exists to avoid.

---

## Corpus 2026-08c — repeated runs on one host

Five runs on a single machine — two `quick`, two `standard`, one `deep` — from
the binary carrying every fix above. Not published: they are from a development
host with a `PerformanceTest` process pinned at 100% of a core throughout, so
they describe a *contended* machine. That is what makes them useful.

### The first measurement of run-to-run reproducibility

Everything before this compared different machines. Two `standard` runs on the
same machine answer a different and more urgent question: **how much does the
headline number move when nothing changes?** A leaderboard is meaningless
without it.

| | run 1 | run 2 | spread |
|---|---|---|---|
| **Total** | 964 | 1004 | **4.1%** |
| Compute | 691 | 680 | 1.6% |
| Memory | 626 | 602 | 4.0% |
| Storage | 922 | 940 | 1.9% |
| Network | 241 | 251 | 4.1% |
| Web | 7424 | 7135 | 4.0% |
| single-core facet | 560 | 561 | **0.2%** |
| multi-core facet | 853 | 825 | 3.4% |

Better than expected on a host that was never quiet: nothing exceeds 4.1%, and
the single-core facet repeats to two parts in a thousand.

`quick` does not hold up nearly as well:

| | run 1 | run 2 | spread |
|---|---|---|---|
| **Total** | 736 | 761 | 3.3% |
| Compute | 675 | 740 | 9.2% |
| multi-core facet | 798 | 952 | **17.5%** |
| single-core facet | 571 | 575 | 0.8% |

A 17.5% swing in the multi-core facet between two runs of the same profile on
the same machine. Five repetitions against `standard`'s seven, and multi-core
throughput is the most load-sensitive thing measured — those two runs started at
load 6.25 and 2.23.

This is a number the project needed and did not have: **`quick` is for triage
and `standard` is the smallest profile whose score is worth comparing.** The
profiles were already designed that way; now there is evidence for saying so,
and it belongs in front of anyone about to submit a score.

### What it confirmed

**The transfer ceiling no longer disqualifies a run that succeeds.** The `deep`
run spent 536870912 bytes against a ceiling of 536870912 — exhausted to the
byte, the exact condition that degraded all three hosts of the previous corpus —
and raised no ceiling warning at all.

**`memory.bandwidth` was flagged in all five runs**, on a different metric
each time, in order `triad.multi`, `sequential_read.multi`,
`sequential_copy.single`, `sequential_write.multi`, `triad.single`.
The host had a pinned background process. Attributing these warnings to
contention would require a matched series without that process.

### An observed change in link speed

The recorded primary interface speed went from 1000 Mbit/s in the
archived Deep run to 100 Mbit/s in the subsequent development series.
Time, workload builds, route and background activity were uncontrolled.
The original notes give the following comparison.

| metric | at 1000 Mbit/s | at 100 Mbit/s | change |
|---|---|---|---|
| `download.single` | 305 Mbit/s | 76 Mbit/s | **4.0×** |
| `download.multi` | 539 Mbit/s | 105 Mbit/s | **5.1×** |
| `tcp_connect.mean` | 24.3 ms | 24.3 ms | — |
| `ttfb.mean` | 61.4 ms | 59.5 ms | — |
| `dns_resolve.mean` | 0.29 ms | 0.37 ms | — |

The reported 105 Mbit/s exceeds the later interface speed. Without aligned
per-stream clocks or route observations this discrepancy is unresolved.

#### 9. The environment digest covered three of the five scored subsystems

`environment_digest` came out **byte-identical** across that change:
`1dac9b9663ee…` on both sides of a fourfold move in a scored category. It exists
to say "this is no longer the same environment" and it said the opposite.

`Inventory::performance_digest` hashed CPU, memory, kernel, virtualisation,
scope and cgroup limits — and nothing at all from storage or network, two of the
five subsystems that are measured and scored. It now includes the primary
interface's link speed, block devices by model, size, transport and rotational
flag, and the root filesystem type. Only the primary interface, because
secondary ones flap and veth pairs come and go; not free space or the I/O
scheduler, because those change without the hardware changing. A digest that
moves on its own is worse than one that misses something.

#### 10. Link speed alone did not predict latency

TCP setup was unchanged at the reported precision. TTFB fell about 3.1%
and DNS time rose about 27.6% from a small base. The raw follow-up
observations needed to quantify uncertainty are unavailable. The archived
hosts reported TCP setup times of 2.09, 4.92 and 24.32 ms. The last two
had the same recorded link speed. This comparison cannot isolate local
processing, remote service time, geographic distance or transit.

In `dbs/0.1.0-dev`, the nominal weights for TTFB, TCP setup, TCP jitter,
TLS handshake and DNS were 1, 1, 0.75, 0.75 and 0.5 respectively. Together
they accounted for **4 of 7** parts of the log mean when all seven network
anchors contributed. That fraction describes exposure to these measurements.
It does not estimate the fraction caused by geography. In
`dbs/0.2.0-dev` the five measurements are diagnostics. Download rates still
depend on both ends of the connection and the path.

### A development run with no recorded validator reasons

A `standard` run on the same host under `dbs/0.2.0-dev`, started at load 4.89:

```
VERDICT: Local        reasons: []
model: dbs/0.2.0-dev  total: 427  total_is_standard: true
unreferenced: dns_resolve.mean, tcp_connect.mean, tcp_connect.jitter,
              tls_handshake.mean, ttfb.mean
```

The original notes reported no warnings. The five latency keys appear
under `unreferenced_metrics`. This observation describes what the validator
reported under that build. It gives no independent assurance of calibration.

The Network score fell from 241–251 in earlier runs to 107. Both the
model and run conditions can affect the difference. An attribution to
a particular change would require recomputing both models on each
identical bundle. The weak-link cap was reported as active.

| | |
|---|---|
| uncapped total | 990 |
| weakest category (Network) | 107 |
| 4 × weakest | 427 |
| **published total** | **427** |
| `weak_link_applied` | true |
| balance index | 0.138 |

The recorded values are rounded, so multiplying the displayed 107 by
four does not reproduce 427 exactly. The original card would be needed
to check the unrounded cap. Its activation illustrates sensitivity to
the weakest category. It cannot diagnose the physical bottleneck.

## Rechecking the archived downloads

Run the following offline on the repository's six originals. The script
verifies signatures, evidence and arithmetic before using any observations.
It retains warm-ups in the source and includes every measured repetition,
including flagged outliers, in this analysis.

```bash
python3 -I scripts/study-network-inventory.py --agent ./target/release/darcbench
```

All three Quick runs omitted Network. The three Deep runs used
`network.transfer@1.0.0`. Each row below covers 11 measured repetitions.
Speeds and rates are in decimal Mbit/s. The last column divides the
requested body bits by the complete attempt time for each repetition,
then takes the median. It illustrates sensitivity to the choice of
denominator assuming full delivery. Version 1 did not record each
stream's delivered bytes and interval, so actual aggregate goodput and
a version 4 equivalent cannot be recovered.

| Run prefix | Streams | Interface hint | Recorded median | Above hint | Target over elapsed |
|---|---:|---:|---:|---:|---:|
| `091150b5b` | 1 | 1000 | 305.40 | 0 | 193.77 |
| `091150b5b` | 4 | 1000 | 539.27 | 0 | 344.52 |
| `74bbe75ac` | 1 | 1000 | 763.10 | 0 | 388.09 |
| `74bbe75ac` | 4 | 1000 | 1179.92 | 11 | 638.35 |
| `90e392e0c` | 1 | 10000 | 2139.12 | 0 | 721.70 |
| `90e392e0c` | 4 | 10000 | 6968.52 | 0 | 1561.26 |

In `74bbe75ac` the four-stream measurements ranged from 1055.90 to
1474.28 Mbit/s. [Version 1](https://github.com/davabe/darcbench/blob/d4fbb52f1159877d515df03426d22f06e425b6bb/crates/darcbench-modules/src/network_transfer.rs#L847-L855)
summed usable individual rates. Each connection could time a different
interval. Body bytes read with headers could also precede that clock.
For four 1 MB streams lasting 0.5 s each and starting 0.1 s apart,
the sum gives 64 Mbit/s while the 0.8 s joint interval gives 40 Mbit/s.
The current `throughput_is_computed_from_body_bytes_and_body_time_only`
test checks this synthetic example. The archived evidence leaves the
actual route, overlap and cause of the discrepancy unknown. The original
scores remain reproducible under their source model.

### Historical anchor comparisons

For each anchored metric take `measured / anchor` (inverted for
`lower_is_better`), divide by the host's median ratio and compare across
hosts. A metric at its host's median ratio reads 1.00. A similar departure
on all three hosts motivates testing the anchor on additional machines.
The geometric mean across these three runs cannot distinguish a biased
anchor from a shared workload or platform effect.
