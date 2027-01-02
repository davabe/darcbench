# Real-time event protocol

The Linux agent uses `darcbench.events/1` for live SSE and local NDJSON.
See [the event definitions](../crates/darcbench-protocol/src/events.rs) and
[ADR-0004](adr/0004-realtime-transport.md).

## 1. Envelope

SSE carries the envelope in its `data` field, with `id` equal to the decimal
sequence number and `event` equal to `type`. NDJSON stores one envelope per
line. This synthetic example shows a measured repetition.

```json
{
  "protocol": "darcbench.events/1",
  "run_id": "run_fbf97974a668f08632f236e434a30f8d",
  "seq": 42,
  "ts": "2026-08-03T06:08:29.260720831Z",
  "mono_ms": 12616,
  "type": "module.sample",
  "module": "cpu.mixed",
  "metric_key": "crypto_sha256.single",
  "rep": 1,
  "warmup": false,
  "value": 315.0,
  "unit": "MiB/s",
  "duration_ms": 250.0,
  "module_progress": 0.5
}
```

| Field | Meaning |
|---|---|
| `protocol` | Major version. Reject an unknown major. Ignore extra fields in known payloads |
| `run_id` | `run_` + 32 lowercase hex characters |
| `seq` | **Gapless**, 0-based, monotonically increasing by exactly 1 |
| `ts` | Wall clock, RFC 3339 UTC. For humans and correlation only |
| `mono_ms` | Milliseconds on the **monotonic** clock since run start |
| `type` | Internally tagged discriminator |

Use `mono_ms` for elapsed time. The wall clock can jump during a run.
Bundle validation records `ClockAnomaly` and invalidates the result if
`finished_at` precedes `started_at`.

## 2. Event families

| Kind | When | Notable payload |
|---|---|---|
| `run.created` | Once, first | `profile`, `modules`, `agent_version`, `scoring_model`, `environment_digest` |
| `run.preflight.started` | Before checks | `checks[]` |
| `run.preflight.completed` | After checks | `risk`, `passed`, `findings[]`, `estimated_duration_s`, `estimated_bytes_written`, `estimated_network_bytes`, `estimated_peak_memory_bytes`, `estimated_write_volume_bytes` |
| `module.queued` / `preparing` / `warmup` / `started` | Per module phase | `module`, `index`, `total`, `phase` |
| `module.sample` | Per repetition | `metric_key`, `rep`, `warmup`, `value`, `unit`, `duration_ms`, `module_progress` |
| `module.telemetry` | Nominally once per second while sampling | CPU busy/steal/iowait, load, memory, swap, frequency, temperature, PSI, disk and network rates |
| `module.warning` | Typed observation | `code`, `message`, `metric_key` |
| `module.completed` | Module finished | `result` contains the `ModuleResult` and available samples |
| `module.failed` | Module errored | `error`, `fatal` |
| `module.cancelled` | Cancellation reached the module | `module`, `index`, `total` |
| `score.provisional` | As results accumulate | `total`, `categories[]`, `uncalibrated` |
| `score.final` | Before completion | Same shape, `provisional: false` |
| `report.generated` | Artifacts written | `formats[]`, `bundle_sha256`, `bytes` |
| `run.completed` | Terminal | `state`, `verdict`, `duration_ms`, `modules_completed`, `modules_failed`, `final_seq` |
| `run.invalidated` | Terminal | `verdict` |
| `stream.heartbeat` | Every ten telemetry ticks | `state`, `last_seq` — no run semantics |

`run.completed` and `run.invalidated` are the protocol's terminal kinds.
The current agent records `run.completed` for committed runs, including
failed and cancelled ones. Inspect `state` and `verdict` separately.
`final_seq` is the zero-based position of that terminal event.

Telemetry can carry `cpu_unavailable` and `cpu_external_unavailable`.
Exclude flagged placeholders when aggregating their respective counters.
`cpu_interval_ticks` counts sampler intervals in a valid CPU delta. A
value greater than one means the counters span missed reads. Use the
aligned delta for the host load guard and exclude intervals crossing a
cycle boundary from that cycle's steal mean. Old producers omit the field.
The tick count measures sampling attempts, independent of wall time.
The optional flags `disk_unavailable` and `net_unavailable` mark pairs of
rate fields with no valid interval. Both numeric fields of an unavailable
source are zero placeholders for v1 readers. Omission in a historical
event cannot prove that a zero was a successful read.

The optional `module.telemetry.agent_rss_bytes` is the resident size of
the agent process at this tick, in bytes. Linux supplies `VmRSS` in KiB.
The agent omits missing, malformed and zero readings. This is a sample
taken during the run. The dashboard peak covers only received samples.
The [signed summary](DATA-MODEL.md) records coverage and endpoints.

After a successful log check, `verify bundle.json --events events.ndjson --json`
reports the total tick count in `event_log.telemetry_ticks`. For any profile,
`event_log.agent_rss` contains the whole-run summary verified against the
log. It is null if no reading was available or the verifier could only
check the historical tick count. Compare `agent_rss.samples` with
`telemetry_ticks` to assess coverage.

The `event_log.agent_rss_by_cycle` list is empty for a single pass or
absent RSS evidence. Otherwise each entry carries the zero-based
`cycle`, scheduled `ticks` in the signed half-open window, and `observed`
using the same coverage fields as the summary. An empty window or a
window with no readable samples has a null observation. Do not subtract
arbitrary endpoints to infer a leak. Different phases can have different
working sets and the process retains evidence until the run closes.

When present, `module.telemetry.procfs` reports separate booleans for
`load1`, `memory` and `swap`. A false flag marks the corresponding numeric
fields as zero placeholders. Memory requires both `MemTotal` and
`MemAvailable`, and swap requires both `SwapTotal` and `SwapFree`.
The two pairs are independent. They describe the visible procfs view,
which can extend beyond a cgroup. The signed summary's `procfs_samples`
uses the same three keys for counts of valid ticks. Current replay checks
the flags, counts and peaks together. A stream either includes the flags
on every tick or omits them throughout. Historical omission preserves
the original figures with unknown coverage.

In logs carrying `cpu_time`, every available residual has a clock record.
The machine deltas are `total_ticks`, `busy_ticks`, `iowait_ticks` and
`steal_ticks`. The agent share uses `process_ticks`, `online_cpus`,
`ticks_per_second` and `elapsed_ns` as described in the
[measurement method](BENCHMARK-METHODOLOGY.md#residual-cpu).
Replay checks all four percentages, the time base and the sum of disjoint
intervals through each event. A stream without these records still permits
summary checks. It provides no independent reconstruction of agent CPU.

Optional `cgroup_cpu` describes an interval of cgroup v2 subtree accounting.
Optional thermal fields include the critical margin and a partial-coverage
flag. A missing field or counter can mean that the host exposed no reading.

## 3. Ordering, replay and idempotency

Subscribe to `GET /api/v1/runs/{run_id}/events` with the bearer header or
the read-only [dashboard cookie](INSTALLER-AND-DISCOVERY.md#dashboard-access).
The UI uses a same-origin `EventSource`. A reverse proxy strips the public
mount before forwarding this path to the agent. Keep buffering off for SSE.

The producer assigns `seq`, appends to the run record and updates the live
replay queue under the same write lock. Process events in order. Discard
duplicates and record gaps explicitly. Reconnect with `Last-Event-ID` set to
the last contiguous sequence number or supply `?last_event_id=`. A valid
numeric header takes precedence over the query parameter. The cursor is
exclusive.

| Source | Behaviour |
|---|---|
| In-process run | Subscribe to the live channel before reading the backlog, then filter overlap by sequence number. Up to 4096 events are buffered per handle. |
| Evicted position while active or unpublished | If the next requested event is older than the buffer, an explicit cursor returns HTTP 410 with `replay_unavailable`. Without a cursor the server sends the available tail, which may start above zero. |
| Evicted position after publication | Once the run is terminal and committed, the server checks the complete stored log and serves the requested range from disk. With no cursor it starts at zero. |
| Slow receiver | The server ends a lagging stream. Resume from the last event successfully received. |
| Stored run without a live handle | Check the recorded log, replay events after the cursor and close the response at EOF. A cursor at or beyond the final position yields an empty replay. |
| Missing or inconsistent stored log | A readable bundle with an unusable log returns HTTP 500 with `event_log_unreadable`. An unknown run returns HTTP 404 with `unknown_run`. |

Live SSE keep-alive comments use a 15-second interval. They do not advance
`seq`. Protocol `stream.heartbeat` events carry sequence numbers and count
towards the signed prefix. Disconnecting a client leaves the run active.

## 4. Client state machine

```mermaid
stateDiagram-v2
  [*] --> Connecting
  Connecting --> Streaming: open
  Streaming --> Streaming: next event
  Streaming --> Reconnecting: transport error
  Reconnecting --> Streaming: resume from Last-Event-ID
  Reconnecting --> Retry: closed, unreadable tail or two empty opens
  Retry --> Streaming: retry once without cursor
  Retry --> Disconnected: closed again
  Streaming --> Done: run.completed or run.invalidated
  Done --> [*]
```

Both consoles use the [live frame reader](../crates/darcbench-agent/ui/live.mjs).
It checks the envelope, the fields used for display and the terminal
sequence number. Named events must agree with the payload type. When
present, the SSE ID must be the decimal sequence number. Extra payload
fields are allowed. The [dashboard reducer](../apps/web/src/useRunStream.ts)
discards duplicates and flags gaps.

The browser retries ordinary disconnects with the last event ID. That ID
can advance even when the client cannot decode the payload. A permanent
close, a disconnect after an unreadable frame or two consecutive opens
without a new readable sequence number trigger one fresh subscription
without a cursor. A client with a bearer can renew its session first.
If the same recovery is needed again, the console stops, clears live
scores and shows the disconnection. The operator can reconnect explicitly.

A fresh tail can establish current activity without recovering every
sample. `GET /api/v1/runs/{run_id}` returns the summary and
`last_seq`, which is null for an index-only response. For a complete local
record, retain `events.ndjson` with the matching bundle.

Both live consoles label even `score.final` provisional until a
successful `run.completed` verdict arrives. A missing sequence number
withdraws the total and category scores for the rest of that view.
Completion without a final score also clears any provisional figures.
Open the saved report to check the full recording. Completion and
calibration are independent. The development model still carries
the uncalibrated label.

The [saved recording view](../apps/web/src/recording.tsx) opens separately
using the existing session cookie and the [review endpoint](API.md).
The agent checks every event on disk and reproduces the score card before
returning a compact projection. The browser checks the requested run,
schema, result counts, chart and log windows and terminal metadata before
display. A failed check or interrupted response discards the view. A
manual retry starts over. Clients that need every event can still request
the authenticated `GET /api/v1/runs/{run_id}/recording` SSE stream.

## 5. Integrity

The live replay queue and the complete run record have different lifetimes.
Standalone `run --json` has no live readers. It omits the replay queue and
broadcast channel and keeps the full ordered log for the same signed
commit. Plain output, the terminal dashboard and `serve --json` all retain
live delivery. An empty subscriber list never disables replay on a live run.
The channel, replay window and reconnecting readers share each immutable
event. A slow reader can finish a snapshot after the window moves on.
The [live replay measurements](experiments/2026-12-30-history.md#live-replay)
cover the cost of taking snapshots and the memory they retain.
A committed report has an immutable bundle. The CLI streams its compact
JSON line and optional pretty export from that same result.

The agent keeps the record in memory until it commits the run directory.
Between Endurance cycles, outside timed modules, the agent compresses
complete 256 KiB blocks with zlib if they shrink by at least one eighth.
Other blocks and the pending tail remain plain. Capacity checks count
every uncompressed byte. The agent restores blocks individually when
writing the ordinary NDJSON file and aborts publication on a decoding
error. The digest still covers the canonical events. A crash before
commit can lose the log.

While encoding a fresh event the agent records the byte ranges of object
members. It keeps the original transport order for the log. For DCJ/1
it orders the members of a separate copy from inner objects outwards,
reusing the encoded values. Array positions stay fixed. The scratch
path handles at most 64 KiB, 1,024 fields and 32 open objects per
event. Larger events, escaped or duplicate keys and special number
representations go through the reference encoder. Those limits select
an implementation and leave the protocol's size limits unchanged.
Failure of either encoding prevents publication. Verification still
canonicalises the entire input independently.

The agent keeps CPU and memory calibration batches in typed arrays during
the run, final scoring and verification. The `module.completed` event and
signed bundle carry the full JSON context, including after an interruption.
Unfamiliar formats retain every field. The live memory check still reserves
space for readers that expand the complete timer table.

Each `module.telemetry` event carries the complete observation. The agent
accumulates the summary in tick order. It retains frequency, temperature,
steal time, interval length and throttling evidence until scoring identifies
the comparison windows. Unavailable readings still occupy their scheduled
positions. The verifier has its own accumulator for the recorded
observations. It checks source coverage, clocks, counter gaps and thermal
stops in order. It computes the RSS endpoints as each signed window closes.
Only a sustained result needs a history of diagnosis inputs. Every event
still passes duplicate-key checks and the full signed prefix contributes to
the digest, including fields unknown to this reader. Memory use during a
run still grows with the number of results and ticks. Finalisation
requires space for the complete bundle.

For a committed run, let `N` equal `bundle.run.event_count`.

1. For each event with `seq` from zero through `N - 1`, hash the canonical JSON
   envelope followed by one LF byte, including the LF after the last envelope.
   `bundle.run.events_digest` stores the SHA-256 digest with a `sha256:` prefix.
   The signed prefix ends with `score.final` in the current producer.
2. Position `N` contains `report.generated`. Its `bundle_sha256` refers to the
   canonical signed bundle. Hashing the pretty-printed file can produce a
   different value.
3. Position `N + 1` contains `run.completed`. Its state and verdict must agree
   with the bundle and its `final_seq` must match its position. The file
   contains exactly `N + 2` records.

The last two envelopes are outside the signed prefix. Their consistency with
the bundle can be checked separately. If signing or storage fails, the agent
can emit a failed terminal event without announcing a generated report.

To check the local evidence pair, run the verifier with the recorded log.

```bash
darcbench verify bundle.json --events events.ndjson
```

The CLI and stored SSE replay use the same
[log verifier](../crates/darcbench-report/src/event_log.rs). It checks the
signature, protocol, run ID, sequence, nondecreasing monotonic offsets,
signed prefix, final score fields, telemetry sample count and terminal
records. The timestamps of the final notifications remain unsigned.

For current evidence with `run.workload_profile`, the verifier also checks
the report formats and byte count, cross-checks module attempts, rebuilds the
telemetry summary from samples using the signed cycle windows and recomputes
the sustained diagnosis. Legacy evidence without that field uses the
historical terminal duration rule and omits full telemetry reconstruction.
Use `--json` to inspect `event_log.telemetry_recomputed` after a successful
paired check. Verifying a bundle alone cannot establish which events a
client received.

When a current stream carries provisional scores, require one after each
completed or degraded result, before another module starts. Recompute it
from the available prefix using the source model and the [live selection
rule](SCORING-SYSTEM.md#25-live-scores). Compare category order, keys,
labels, calibration and provisional status exactly. Use the score card's
numeric tolerance for weights and values. V1 streams containing no live
projections can still be checked against their final card. This cannot
establish what a viewer saw during the run.

Warnings and attributed telemetry must name a module in the plan. A
heartbeat cannot reference its own or a subsequent sequence number.
Other events can interleave between reading the sequence and publishing
the heartbeat.

### Checking a current attempt

For each pass, `module.queued`, `module.preparing`, `module.warmup` and
`module.started` must identify the same module, zero-based index and plan
width. Their phase fields are absent, `calibration`, `warmup` and
`measure` respectively. Cancellation carries no phase. A single
terminal event closes the attempt. Its elapsed interval
must cover the result duration, allowing one millisecond for truncated
envelope clocks. The signed run duration covers the sum of all attempts,
including failures, and reaches at least `score.final`.

Each started Endurance cycle requires one telemetry window, including
a partial last pass. Cancellation before the first dispatch can open a
single final window without attempts. If there is a preceding pass, it
must have visited the whole plan, made progress and left time for the
next pass. The runtime repeats no cycle that produced zero measurements.

For storage v3 a passed preflight must include one nonblocking
`storage.wear` warning. Check the fixture once for space. Add five write
shares per phase for logical writes, including the two probe phases.
This adds 4,800 MiB for Quick and each Endurance pass, 9,900 MiB for
Standard or Web Only, and 24,000 MiB for Deep. The underlying workload
profile selects the schedule even for a custom selection. Other writers
can raise both totals, so mixed selections provide lower bounds. Endurance
reserves full passes before starting and only refunds unspent bytes when
a completed or degraded attempt accounts for them.

The verifier also checks when each serial observation could first have
been emitted. It charges the minimum feasible calibration time before the
first warm-up of each CPU, memory or storage series with recorded probe
evidence. This also covers the probes from PHP 1.1 and 2.0, Node file
I/O starting in 2.0, and the offered-load search before Web 2.x latency.
It carries fractional milliseconds forward. Delays after an
early observation cannot pay for missing work before that observation.
For Endurance, elapsed time through the previous terminal event can rule
out another pass even when the module durations alone would allow it.

Busy, I/O wait and stolen time occupy disjoint CPU shares. Their sum
cannot exceed 100% apart from numerical round-off. Residual CPU is bounded
by busy CPU in the same observation. The peak can exceed the **mean** busy
share across the run. A missing observation supplies zero placeholders
and contributes no CPU time to the mean. Each recorded cgroup interval
has a positive duration. The total of these intervals must fit between
preflight completion and the timestamp of each successive reading.
Aggregated CPU use and throttle time can exceed wall time. No instantaneous
CPU-use bound follows from a quota averaged over its replenishment period.

The harness numbers `module.sample.rep` from zero across the entire series.
The result restarts `MetricSample.rep` at zero after warm-up. Match by
position, preserving the phase flag. For each completed or degraded
attempt the verifier applies the
[workload's stream contract](../crates/darcbench-report/src/evidence/stream.rs).

| Source | Observations emitted |
|---|---|
| CPU and memory | All warm-ups and measured repetitions, including adaptive batches |
| Storage | One series per timed operation. Read and write p99 reuse QD1 operations |
| Local web | Five capacity series and mean latency when scheduled. The latency tail reuses requests |
| Transfer | One TCP series for the path probes and one per attempted download shape |
| PHP and Node | Seven series, including observations that failed subsequent quality checks |
| Container services | No repetition harness events |

Each expected series binds module, key, unit, order, warm-up, value and
duration wherever the result retains a second copy. Successful script
invocations must imply one integer batch even after a checksum mismatch
withholds the result. Compare it with recorded calibration where available.
Failed invocations retain their zero sentinel and observation slot.

Interrupted attempts can stop at any position, including the last.
Check the prefix against the producing version's order, unit, absolute
index, warm-up count and sample ceiling. Reconstruct each adaptive
decision from the first measured batch. The clocks and rates still
constrain CPU iterations, memory page and step counts, storage queue
depth and phase budgets. Only fixed worker versions allow a test of
per-worker alignment. Without a memory plan, pages times passes do
not identify the two factors separately.

For interrupted network v4 work, each successful download requires its
full payload. Check a lower bound on charged bytes against the partial
transfer record. Failed requests may also consume bytes. A worker panic
can leave the amount unknown. A consistent partial log supplies no
performance result for the interrupted attempt.

After validating the complete log, a paired check of a current
recording reports one `event_log.interrupted_streams` row per
[recognised nonempty interrupted stream](API.md). It preserves the
counts and last sample location for diagnosis. Earlier versions of the
reader omit this array. The projection adds no events, changes no signed
fields and requires no separate replay.

An unknown workload version has no assumed sample schedule.
These checks detect inconsistent accounts of a run. An operator
controlling the signing key can still fabricate mutually consistent data.

The CLI reads one envelope at a time and retains the current attempt's
observations plus the telemetry needed for diagnosis. Stored SSE replay
uses the same reader. It checks the entire file, including the prefix
through `Last-Event-ID`, before sending anything. Verification time still
scales with the full log.

For delivery the server keeps the original file open and indexes the
selected lines in batches of up to 128 events or 256 KiB. An individual
larger event occupies its own batch, up to the normal 16 MiB event limit.
The index records each batch's byte length and SHA-256 in memory, plus a
one-byte tag per selected event. As the client reads, the server rereads
one batch at a time and checks its bytes against the index. It reuses
JSON only when it matched the redacted typed envelope byte for byte.
Other events are decoded and serialised again. A truncated
or changed batch closes the stream before the affected event. Appended
lines beyond the verified recording never enter that response. Each new
connection verifies the recording again. These local checks leave the
signed prefix and its two terminal notifications unchanged. See the
[paired verification study](experiments/2026-12-15-event-replay.md).

## 6. Compatibility

The envelope version stays at `darcbench.events/1` for additive fields.
Consumers can ignore extra fields in known payloads. Display clients should
tolerate unfamiliar event kinds. The Rust tagged enum requires a recognised
kind for typed decoding. Do not drop unknown events when checking an ordered
log. A breaking wire change requires a new major protocol version.

## 7. Transport bindings

| Transport | Scope |
|---|---|
| SSE | Authenticated read-only live events and stored replay |
| NDJSON | Complete local record of a committed run |
| WebSocket | Outside the design in ADR-0004 |
| Private history | Opt-in resumable upload of the signed bundle over a Unix socket. The local NDJSON file stays with the operator. |
