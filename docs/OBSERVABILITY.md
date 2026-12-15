# Observability

Two distinct things share the word "telemetry" here, and conflating them would
be a design error:

1. **Measurement telemetry** — what the machine under test was doing during a
   run. This is *evidence*, part of the result, and lives in the bundle.
2. **Operational observability** — whether the agent and control plane are
   healthy. This is diagnostics.

## Measurement telemetry

The sampler targets **1 Hz** and skips missed deadlines. The watchdog
checks its initial reading before any module can start. The event stream
includes that reading if it stops the run or counts toward the absolute
temperature limit. Its CPU and I/O rates are unavailable. The next sample
is due one interval later. The smoke test times a batch of 20 calls and requires
its mean to stay below 25 ms. See the [counter experiment](experiments/2026-12-15-telemetry-counters.md)
for measurements and failure cases.

| Series | Source | Interpretation |
|---|---|---|
| CPU busy, wait and steal | `/proc/stat` deltas | Busy excludes wait and steal. Steal alone cannot identify a cause. |
| External CPU busy | Host busy minus agent and reaped child CPU | Estimates residual work. Live children and delayed accounting can distort individual values. |
| Cgroup CPU | Visible v2 subtree counters | Usage and reported throttling can include other processes. |
| Load 1m | `/proc/loadavg` | Runnable and uninterruptible work |
| Memory used, total and swap | `/proc/meminfo` | System memory pressure can differ from cgroup headroom. |
| CPU frequency | The selected CPU's scaling frequency or CPU information | A point reading subject to frequency policy and scheduling |
| Temperature | Identified thermal and package sensors | Availability and critical margins depend on exposed channels. |
| PSI CPU, I/O and memory | `/proc/pressure/*` | Some-stall averages over ten seconds |
| Disk rates | `/proc/diskstats` deltas and sysfs topology | Whole leaf devices, excluding partitions, loop and RAM disks |
| Network rates | `/proc/net/dev` deltas | All non-loopback interfaces. Traffic can cross multiple virtual interfaces. |

The full sequence is stored in `events.ndjson`. The bundle contains a
summary and cycle coordinates. The [event protocol](REALTIME-PROTOCOL.md)
defines missing-value flags. An unavailable read cannot establish idle
capacity. An interval spanning a failed CPU read still informs the load
guard when both machine and process counters are aligned and the entire
interval is eligible. A container workload between samples invalidates the
overlapping delta for this guard. Exclude the interval
from a cycle mean if it began in an earlier cycle.

A frequency drop compares observations. Thermal control, workload mix,
power policy and scheduling can all affect frequency. The sustained
diagnosis presents independent signals. Identifying credit exhaustion
requires provider evidence or a controlled experiment.

## Operational observability

### Logs

Structured via `tracing`, to **stderr** so `--json` on stdout stays clean.
`--log error|warn|info|debug|trace`, or `DARCBENCH_LOG`. `--json` switches logs
to JSON too.

Logging rules: never log the access token (it has no `Display`), never log the
private key (`Debug` prints only the key id), never log identifying inventory
values outside a `Reveal` scope.

### Health

`GET /healthz` — unauthenticated, returns status and agent version, nothing about
the machine.

`GET /api/v1/meta` — unauthenticated, returns protocol and scoring versions and
whether the model is calibrated. Deliberately reveals nothing about the host: an
unauthenticated caller learns an agent is here and nothing else.

### The event stream as observability

`events.ndjson` is a complete, sequence-numbered, timestamped record of
everything a run did, with two clocks. For diagnosing "why did this run behave
strangely" it is more useful than any log, and it is retained by default.

## Phase 5 — control plane

OpenTelemetry traces and metrics. Trace spans: upload → validate → rescore →
publish. Metrics: runs ingested, validation outcomes by verdict, rescoring lag,
queue depth. Structured logs correlated by `run_id`.

Metrics the product will care about, chosen now so instrumentation is not
retrofitted:

- Share of uploaded runs that are `Invalid`, and why — a rising rate means either
  a real problem or an attack.
- Distribution of `Partial` reasons — tells us which modules to build next.
- Score recomputation mismatches — the tamper signal.
- Median CV per module per provider segment — the noisy-neighbour dataset, and
  arguably the most commercially interesting thing DARCBench will ever hold.

## Not collected

No usage analytics, no update checks, no crash reporting, no phone-home of any
kind in standalone mode. The agent makes **no outbound connection** unless a run
explicitly requires one (network modules) or the operator opts into upload.
