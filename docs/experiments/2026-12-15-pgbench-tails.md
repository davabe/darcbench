# PostgreSQL latency tails under an open schedule

15 December 2026 · PostgreSQL 17.12 · Disposable Linux guests

## Question

How far does the normal approximation used by `database.oltp@1.0.1`
depart from the scheduled p95, and how much could logging disturb a phase?
Use the summary and the transaction log **from the same phase** for the
first question. Use adjacent, order-balanced pairs for the second.

## Reproduce the analysis

Run `python3 -I scripts/study-pgbench-tails.py` from the checkout.
[All 32 phase summaries](data/pgbench-tails.csv) include the slow phases.
Transaction logs and unredacted process transcripts stay in the private lab.
The CSV reproduces the comparisons below. It cannot recover a distribution
from a percentile.

## Method

- Two fresh, disconnected QEMU TCG guests, each with two x86-64 vCPUs,
  6 GiB RAM, Linux 6.8.0-155, no disks, host shares or external interfaces.
  Each guest created its own empty PostgreSQL 17.12 cluster as uid 1000,
  listening only on its loopback. PGDATA was in RAM. Shared buffers were
  128 MiB, JIT off. Each guest initialized a new database at scale 10 once,
  ran 16 phases and stopped PostgreSQL before powering off.
- The client and server came from the same PGDG build for Ubuntu 24.04.
  This tests PostgreSQL's measurement format under emulation. Production
  requires the separate, pinned image and sandbox policy in the manifest.
- Each trial ran a select-only and a read-write phase. Even-numbered pairs
  ran the read first and odd pairs ran the write first, counting from zero.
  Each phase used `-c 4 -j 4 -T 20 -r --rate 200`, adding `-S` for reads.
  Adjacent trials shared `--random-seed 971113 + pair_index`. A seed fixes
  a pseudo-random stream, while execution and contention still vary.
  The seed is an experimental control. Production uses pgbench's default.
- A used the ordinary summary. B added `-l --log-prefix` with unique
  phase prefixes. Block one ran ABBA BAAB in the guest's RAM-backed
  account directory. Block two ran BAAB ABBA in PGDATA and also compared
  the bounded directory collection with all four individual worker files.
  The path and order both changed across blocks. Treat each block as a
  replication of the comparison, with possible database history effects.
- Each B phase had one file per client thread. Parse the seven
  [PostgreSQL 17 log fields](https://www.postgresql.org/docs/17/pgbench.html#PGBENCH-TRANSACTION-LOGGING)
  and require consecutive transaction numbers per client, script zero,
  nonnegative schedule lag and latency at least as large as that lag.
  Each phase reported zero failures. Counts, mean, population standard
  deviation, mean lag and maximum lag agreed with the stdout summary
  within its three-decimal millisecond precision. Sort **all** scheduled
  latencies in microseconds and take one-based rank `ceil(p × n)`.
  No interpolation, trimming, averaging of client percentiles or
  subtraction of scheduling delay.
- Compute the historical estimate from the printed mean and standard
  deviation as `mean + 1.645 × sd`. Relative error is
  `100 × (estimate / observed − 1)`. Compare throughput and phase
  means with `100 × (B / A − 1)` within each pair.

## Results

Each cell gives the median and [minimum, maximum] across eight phases or
eight pairs. There were 31,473 read and 19,959 write log entries.

| Measure | Select-only | Read-write |
|---|---:|---:|
| Estimated p95 error | −8.439% [−11.692, −6.981] | +1.146% [−2.701, +3.697] |
| Observed p95, ms | 20.273 [18.583, 21.328] | 7,157.386 [6,178.393, 7,767.756] |
| Throughput change with logging | +0.011% [−0.052, +6.048] | +3.420% [−3.934, +34.607] |
| Mean latency change with logging | +0.381% [−95.708, +10.814] | +3.573% [−21.865, +7.923] |
| Log bytes per phase | 140,217 [139,083, 141,418] | 103,870 [98,834, 109,145] |
| Mean schedule lag above 5 ms in A / B | 3 of 8 / 0 of 8 | 8 of 8 / 8 of 8 |

## Decision and uncertainty

The approximation missed the read p95 in the same direction in each B
phase. Write latencies include substantial backlog. They say little about
an unloaded commit. The paired shifts are too variable to infer that
logging has negligible overhead, or that it improves throughput. Trials
share a guest and database within blocks, and the host also ran other
work. Report ranges instead of treating 51,432 transactions as independent
replications. These are method checks and convey no hardware rating.

Version the logged workload separately. Retain the scheduled latencies
and their lag for verification. Give observed tails their own unscored
keys. Keep the estimate under its original name and weight until a new
model has independent calibration and a historical replay policy. Preserve
the saturation warning even when all transactions succeeded.

## Workload 2.0.0

The throughput commands still use eight clients without logging. Only
the rate-limited phases use `-l` and per-phase log prefixes in the private
PostgreSQL tmpfs. The client and server share the same CPU and memory
budget. Logs can perturb the second scheduled phase through cache and
memory pressure as well as through their direct cost. The 2.0.0 major
separates this experiment from the historical measurements.

A signed `{read,write}.latency_mean.phase` object contains the offered rate,
the parsed summary and a trace. Each trace row holds four unsigned integers
in order, the client ID, one-based transaction number for that client,
latency in microseconds since the scheduled start and scheduling lag in
microseconds. Arrival epochs are checked for syntax and omitted. File order
is immaterial across clients. The contract requires contiguous sequences
for all four clients. A phase can retain at most 8,192 rows, more than
twice the expected 4,000. Any overflow, malformed line, missing client,
read failure or discrepancy with the summary invalidates the phase. No
percentile is computed from a prefix. The signed records still retain
usable rows from an incomplete log.

The producer uses integer first and second moments. The report verifier
uses two passes around the mean. For the printed three-decimal millisecond
statistics, both allow a half microsecond for rounding plus 0.001 µs for
floating-point error. Both check mean latency, population standard
deviation, mean lag and maximum lag. A mean lag over 5 ms on the printed
summary requires a phase-specific saturation warning. Ranking uses integer
arithmetic with ties retained. A p99 with exactly 100 transactions has one
observation above its rank. That threshold permits a diagnostic, with no
claim of a precise population percentile.

| Offline challenge | Controls | Before | After |
|---|---:|---:|---:|
| Alter, remove or duplicate a phase descriptor in a real summary | 36 summaries | 756 of 756 changes admitted | 0 of 756 admitted |
| Damage the beginning, end, count or collection status of a transaction log | 16 logs | Logs unavailable | 0 of 64 admitted |
| Alter signed phase fields or rows before checking evidence independently of signatures | 16 phases | Traces unavailable | 0 of 112 admitted |

The 36 controls comprised four original timed phases and the 32 study
phases. All 48 observed quantiles from the 16 logged phases matched a
separate Python calculation on the original 51,432 transactions. The
producer and verifier agreed on every complete trace after JSON round
trip. These checks detect internal contradictions. A consistently
fabricated summary and trace could still agree.

Synthetic regression tests exercise both development scoring models,
the 5 ms boundary, 19/20 and 99/100 transactions, dropped warnings,
altered metrics and invented omissions. Run the following from the checkout.

```sh
cargo test --locked -p darcbench-modules --lib database_oltp::
cargo test --locked -p darcbench-report --lib evidence::
cargo test --locked -p darcbench-scoring --test model_contracts
```
