# Data model

The Linux agent keeps measurements, context and versioned scores in a signed
bundle. The run index and reports are derived views. Keep the bundle and its
event log together for independent checks.

Verification requires unique decoded JSON object members at every depth,
including in terminal notifications. Each event is limited to 16 MiB of
JSON excluding its line ending. A bundle may have an authentic signature
even when the accompanying log is incomplete or ambiguous. Check signature,
score reconstruction, evidence coverage and event consistency separately.
See the [negative controls](experiments/2026-12-15-bundle-input.md).

## Entities

The original model below includes planned public and organisational entities.
It describes the product design across phases. The current private service
uses a narrower schema documented in
[Private operation](../apps/control-plane/PRIVATE.md).

```mermaid
erDiagram
  ORGANIZATION ||--o{ TEAM : has
  TEAM ||--o{ USER : contains
  ORGANIZATION ||--o{ AGENT : registers
  AGENT ||--|| SERVER : "runs on"
  SERVER ||--o{ ENVIRONMENT_SNAPSHOT : "observed as"
  AGENT ||--o{ RUN : executes
  RUN ||--|| ENVIRONMENT_SNAPSHOT : captured
  RUN ||--o{ MODULE_RESULT : produces
  MODULE_RESULT ||--o{ METRIC : contains
  METRIC ||--o{ SAMPLE : "retains every"
  RUN ||--o{ TELEMETRY_POINT : samples
  RUN ||--|| SCORE_CARD : "scored into"
  RUN ||--|| VERDICT : judged
  RUN ||--o{ RAW_ARTIFACT : stores
  BENCHMARK_MODULE ||--o{ MODULE_VERSION : versioned
  MODULE_VERSION ||--o{ MODULE_RESULT : "produced by"
  PROVIDER ||--o{ PRODUCT_PLAN : sells
  PRODUCT_PLAN ||--o{ SERVER : "instance of"
  RUN ||--o{ PUBLIC_REPORT : "may publish"
  RUN ||--o{ COMPARISON : "participates in"
  USER ||--o{ AUDIT_EVENT : generates
```

## The evidence layer

| Type | Rust | Key fields |
|---|---|---|
| `Sample` | `MetricSample` | `rep`, `value`, `duration_ms`, `warmup` |
| `Metric` | `Metric` | `key`, `label`, `unit`, `direction`, `value`, `summary`, `samples[]`, `outliers[]` |
| `Summary` | `stats::Summary` | `n`, `min`, `max`, `mean`, `median`, `stddev`, `cv`, `ci95` |
| `ModuleResult` | `ModuleResult` | Module ID and version, cycle, status, timestamps, metrics, warnings and context |
| `EnvironmentSnapshot` | `Inventory` | Platform, CPU, memory, storage, network, software and collection gaps |
| `TelemetryPoint` | `TelemetrySnapshot` | CPU and cgroup counters, load, memory, swap, frequency, thermal readings, PSI and I/O rates where available |

Sampled metrics retain physical units. A warm-up sample has `warmup: true`
and is excluded from the measured summary. Measured repetitions can restart
`rep` at zero. Outlier indices preserve the underlying observations. Some
metrics support summary-only evidence. The verifier reports these separately
from metrics it can check against samples.

The agent records workload comparability under
`context["darcbench.comparability"]`. The fingerprint covers the module ID,
workload major version and the manifest-declared facts resolved from module
context, agent metadata and the redacted environment. Keeping this record in
the existing context map lets earlier `darcbench.bundle/1` readers retain it.
Verification recomputes the fingerprint. A missing record leaves comparability
unknown. `run.comparability_not_recorded` can identify unresolved facts.
The inventory's `gaps` describe missing observations.

The local comparison key can include observations already signed outside
the original fingerprint. CPU 1.1.1 through 1.2.0 require the complete
`isa_dispatch` map for this derivation. The index and cycle diagnostics
verify the version's own fingerprint first. CPU 1.2.1, 2.0.0, 3.0.0 and 4.0.0 include this map
directly. Their different majors separate the two allocation policies. The original record, signature and score card remain unchanged.

## The derived layer

`ScoringModel::score_run` takes the selected profile and module results.
The score card records the scoring model, category and composite scores,
stability, efficiency, missing required categories and unreferenced metrics.
`total_is_standard` and `uncalibrated` describe separate properties. A
provisional model can produce a standard total that remains uncalibrated.

Validation returns a verdict with a state, typed reasons and validator version.
The lifecycle in `run.state` describes completion, cancellation or failure.
It is possible to finish a run and receive a `Partial` verdict.

## The bundle

The `darcbench.bundle/1` schema separates the run plan, evidence and derived
outputs. Optional fields can be absent in earlier records.

```text
Bundle
├── meta       schema, protocol, agent_version, build_target, build_profile,
│              generated_at, optional agent_build_hash
├── run        run_id, profile, workload_profile, cycle_target_minutes, state,
│              started_at, finished_at, duration_ms, modules, environment_digest,
│              events_digest, event_count, stopped_because, guards_not_enforced,
│              comparability_not_recorded
├── environment  redacted inventory
├── modules[]  measured attempts with cycle and status
├── scores     versioned ScoreCard
├── verdict    recorded validation result
├── telemetry  summary with available counter coverage and cycle windows
├── sustained_diagnosis  optional observations for cycling runs
└── signature  Ed25519 over DCJ/1 canonical JSON excluding this field
```

`run.profile` records the classification. `run.workload_profile` identifies
the sampling plan used even if explicit module selection made the run custom.
`run.modules` is the plan. `modules[]` contains the recorded attempts, which
can span multiple cycles or stop before all modules have run.

`environment_digest` fingerprints performance-relevant inventory such as CPU
topology, memory size, kernel, storage devices, link speed and cgroup limits.
Available affinity information also contributes. A digest can link results
across runs. It cannot establish machine identity or continuous stability.

The [memory capacity view](API.md#get-apiv1inventory) uses signed
`environment.memory` and `environment.platform` fields when rendering a
stored report. Visible memory use is total minus MemAvailable and can
include other processes. Neither it nor swap use estimates per-process
consumption. A historical inventory without the remaining allowance
cannot establish current-style headroom. Volatile usage and headroom are
excluded from the environment digest.

The optional signed `telemetry.agent_rss` covers the local agent process.
It reports `samples`, `min_bytes` and `max_bytes` from successful observations.
`first_bytes` and `last_bytes` are null if the respective boundary tick
lacked a reading. Both refer to the same observation for a single tick.
No valid observations means the whole object is absent. Historical reports
may lack this signal. A verifier with the event log reconstructs every field.
A sampled maximum can miss short peaks. Resident memory includes shared
pages and retained results, excludes child processes and does not measure
live allocator objects. The observation does not contribute to scoring,
admission, the inventory digest or comparison eligibility.

`events_digest` covers the first `event_count` ordered envelopes. The two
final notifications refer back to the completed bundle. The full telemetry
series is in `events.ndjson`. See the
[event integrity contract](REALTIME-PROTOCOL.md#5-integrity).

## On-disk layout

The [state directory](INSTALLER-AND-DISCOVERY.md#state-and-removal) contains
the local installation identity, derived metadata and run artifacts. Optional
entries depend on the commands used.

```text
<state>/
├── .darcbench-state-v1          managed state marker and operation lock
├── agent.key                    private Ed25519 seed, created with mode 0600
├── index.db                     local SQLite projection
├── proxy.json                   optional reverse proxy receipt
├── scratch/                     temporary workload data
├── external/<session_id>.json   separate external load session record
└── runs/<run_id>/
    ├── bundle.json
    ├── report.html
    └── events.ndjson
```

SQLite may also create journal, WAL and shared-memory files. Proxy or
external-session commands can create state before the signing identity exists.
The key must be private, owned by the effective user and have one link.
The agent validates the directory layout and regular files. Run paths use
parsed run IDs and fixed artifact names.

On Linux the agent prepares `runs/.<run_id>.partial`, writes and syncs the
HTML and event log, then writes and syncs the signed bundle. Only the
directory rename publishes the files. It cannot replace an existing run.
Interrupted writes can leave a staging directory. Inspect
unexpected files before attempting removal. A separately requested
`run --output` writes an additional bundle in an existing directory outside
agent state. The agent resolves the parent before the run and holds it
open until export. Only a new private file can be created. A late write
failure can leave an incomplete export. It returns exit 1 and preserves
the primary terminal or JSON output and any committed run in history.

When publication fails before the rename, the agent signs a failed,
invalid result for the caller. The optional `run.stopped_because` field
retains the publication failure and any earlier stop reason. Capacity
diagnostics use aggregate figures. Raw I/O errors stay out of the bundle.
This result has no committed directory. A partial staging directory
may still exist and is reported by `status`.

In server mode, reopen either dashboard while that agent process is still
running. Its [active view](API.md#get-apiv1runs-get-apiv1runsrun_id)
also returns `unsaved_run_ids` when a signed result exists only in memory.
Download the JSON after any active measurement ends and before stopping
the agent. It records a failed run for diagnosis. There is no complete
saved event log, history entry or score eligible for comparison. Reloading
the page preserves access. Restarting the agent loses it. For this file,
`darcbench verify --json <file>` can return exit status 3 alongside
`"signature_valid": true`. The signature authenticates a failed attempt.

## Local filesystem paths in CLI JSON

`doctor.state_dir`, `verify.path` and `status.interrupted[].paths[]`
use JSON strings for UTF-8 paths. A Unix path that cannot be encoded as
UTF-8 uses an object such as `{"unix_bytes_hex":"2f61ff"}`. Decode each
pair of hex digits into one byte to recover the exact path. Replacing
invalid bytes with a display character could select a different file.
These fields belong to CLI output. They add no paths to the signed bundle.

## Local index and API

The standalone index uses SQLite `user_version = 7`. It projects run metadata,
metrics, categories and module comparability from bundles. The agent recognises
its database layout before migration. It can rebuild older supported projections
from the bundles and refuses foreign or newer schemas. If opening the index
fails, the run manager can fall back to an in-memory index. A missing history row
alone does not establish that a bundle was lost.

At dashboard startup, idle status and pruning, reconciliation considers run directories
with valid IDs. For a new or changed bundle it checks the directory ID,
the signature under the embedded key and the file identity across the read.
The first check also refreshes older cached entries that predate this
signature requirement. The scan reads the stored summaries once and retains
only file identities and run IDs for matching. If a summary can no longer
be decoded, its valid ID allows reconstruction from the signed bundle even
when the file has not changed. Rows with unusable IDs make the history
incomplete and cannot supply filesystem paths. The [history experiment](experiments/2026-12-30-history.md)
measures the scan and JSON export on a synthetic archive.

Missing, unreadable or unauthenticated files lose
their cached rows. The agent leaves the files untouched. Restoring
the original makes it eligible for indexing again. The cache compares device,
inode, size, change time and modification time. A restore that preserves size
and modification time on another inode now triggers a refresh. Timestamps
can collide. A listing is a cache view. Verify the actual evidence before
trusting a result.

The command-line runner writes its own row after publication and leaves
older files for the next history check. While a run or prune holds managed
state, `status --json` returns `state_busy: true`, `history_checked: false`
and `interrupted: null`. It reads only existing rows from a compatible
index. The list can be stale or empty. Older cache entries with no recorded
signature check have no visible total until reconciliation. A history check refreshes the
index against files. It does not independently validate the measurements.

| Operation | Behaviour |
|---|---|
| `darcbench status --limit 20` | List recent indexed runs. The default limit is 20. |
| `GET /api/v1/runs` | Return in-process summaries followed by rows from the most recent 200 indexed runs, skipping IDs already listed. |
| `GET /api/v1/runs/{id}` | Return `summary` and `last_seq`. The cursor is null for a run represented only by the index. |
| `GET /api/v1/runs/{id}/bundle` | Return the signed JSON for a finished run, subject to legacy privacy checks. |
| `GET /api/v1/runs/{id}/report` | Render HTML from the bundle. |
| `GET /api/v1/runs/{id}/events` | Stream live events or replay a verified stored log. |
| `GET /api/v1/runs/{id}/recording` | Verify the published bundle and log and replay saved events over SSE. |
| `GET /api/v1/runs/{id}/review` | Reproduce the score card and return a compact local view of a fully checked recording. |
| `GET /api/v1/runs/{id}/score` | Recheck the open recording by digest and return the score breakdown for its selected cycle. |
| `GET /api/v1/runs/{id}/sheet` | Recheck the same recording and return a printable HTML summary for the same scoring cycle. |
| `GET /api/v1/runs/{id}/samples` | Check the recording again and return one series for a specific bundle digest, module, metric and cycle. |
| `GET /api/v1/runs/{baseline}/compare/{candidate}` | Load the two saved bundles and validate the pair independently of the cached listing. |

These endpoints require [authenticated access](INSTALLER-AND-DISCOVERY.md#dashboard-access).
Historical summaries map `started_at` to `created_at` and expose module IDs.
The index retains versioned module references. `progress` is the number of
`Completed` or `Degraded` attempts in the last cycle divided by the number
of planned modules, bounded to the interval from 0 to 1. An empty plan has
zero progress. For cycling runs the last recorded telemetry window identifies
the cycle, falling back to the latest module cycle when windows are absent.
An incomplete last cycle can leave progress below 1 after a run stops.

`darcbench compare <baseline> <candidate>` and the comparison endpoint expose
comparability and its reasons separately from metric ratios. Check
`comparability_status` and the row's `change_available` flag before using
the direction-adjusted ratio. For eligible rows a ratio above one favours
the candidate. Web latency needs a matching offer on both sides. The
`web_latency` object retains the absolute rate, fraction of capacity and
range of successes per window from each verified result when available.
Invalid signatures prevent comparison. Degraded or incomplete modules and
failed independent checks can make a pair incomparable.

CLI `compare --recordings` adds a `recordings` object only when both
supplied directories pass recording verification. Its `baseline` and
`candidate` entries hold the canonical `bundle_digest` checked against
`report.generated`, the total `events` including both final notifications,
and `telemetry_recomputed`. A historical recording may lack telemetry
coverage counters. The digest identifies the canonical result and can
differ from the SHA-256 of the formatted JSON file. Directory names are
omitted. No endpoint takes an external path.

### Live CLI progress

With [local control](OPERATIONS.md#control-from-a-second-terminal),
`status --live --json` and a successful `cancel RUN_ID --json` return one
transient object with `schema` equal to `darcbench.live/1`.

| Fields | Meaning |
|---|---|
| `run_id`, `profile`, `state` | Current run identity, selected profile and lifecycle state. |
| `elapsed_ms`, `target_minutes` | Monotonic time since the handle was created and optional cycling target in minutes. |
| `pass`, `module` | One-based pass (null before the first pass) and current module ID (null between modules). Pass 1 corresponds to signed cycle 0. |
| `completed_in_pass`, `planned_per_pass` | Completed or degraded modules this pass and number planned in each pass. |
| `cancel_requested` | A request to stop has been recorded. Cleanup and publication can still be in progress. |

These observations can change while the command is in flight. They carry
no signed evidence, measurements or score. Use the final report to check
what finished.

## Reports and verification

`darcbench report [run_id]` prints a stored bundle. Without an ID the agent
checks signed bundles and selects the completed run with the latest signed
`finished_at`. The smallest run ID breaks a tie, as in local history and
retention. Copying an old file or rebuilding the index preserves that order.
Unreadable or unverified runs are skipped with a warning. An explicit ID
also allows inspection of a cancelled or failed run and never falls back
to a different run. Signature verification alone does not establish
measurement validity or the accuracy of the machine clock.

`--summary`, `--score`, `--sheet`, `--samples` and `--timeline` use the same selection
and check the local `events.ndjson`. They verify the signed prefix and cross-check the
two final notifications. A damaged or missing log for the selected run
stops the check. It never substitutes a different log or falls back to
another run after selection. The [terminal guide](READING-A-REPORT.md#terminal-check)
explains output and exit statuses.

`--html` renders the report. `--diagnostics` prints derived JSON separate
from signed evidence. Diagnostics require a verified signature, consistent
measurement evidence and a matching score card under a supported model.
The independent `verdict` accompanies the diagnostics. A cancelled run
can have consistent observations and still have an invalid verdict.
For supported `web.static` 2.x versions, `cycles[].web_latency` describes
the offered rate, small-object capacity fraction and each measured
repetition. A missing phase gives null. A window without successes
keeps its errors and has null `p99`. Otherwise `rank` is one-based and
`positions_above_rank` counts sorted positions. `strictly_slower`
counts only responses above the tied group. Dispatch-delay p99 covers
scheduled requests including failures. Process CPU covers every thread.

For `web.static` 2.2.0, `cycles[].web_capacity` adds the connection count
and five `shapes`. Each combines measured windows of a single metric.
`body_bytes` counts successful payloads. `window_ns` sums elapsed time.
`cpu_windows` counts available process deltas out of `repetitions`.
Missing coverage leaves `process_cpu_ns` and `process_cpu_pct` null.
`cpu_us_per_success` also requires positive CPU readings, no errors and
no idle windows. Older results omit this object. See
[clock evidence](BENCHMARK-METHODOLOGY.md#clock-evidence).

Independent verification counts distinct Web latency keys with a zero
timing despite successful responses in a measured window. The field
`unresolved_web_latencies` includes series withheld by the producer.
An all-error window is a request failure. A warm-up is outside the count.
Neither case establishes a zero response time.

For `storage.mixed` 3.0.0 through 4.0.0, each diagnostic cycle includes
`storage_write_windows` for writes with five measured repetitions.
`workload_ratio` comes from the verified online check. `diagnostic_ratio`
uses two observations per end. `workload_width` and `diagnostic_width`
count observations per end. Both ratios invert sync cost.
`opposite_directions` means one ratio is above 1 and the other below 1.
`threshold_disagreement` means exactly one ratio is below 0.70. This view
adds no scoring inputs. No rows are needed when window widths agree.

In 4.0.0, `context.plan.calibration_policy` is `median_of_three_v1`.
Each primary key in `context.io_counts` stores `ramp_elapsed_ns`,
`probe_elapsed_ns` in the same order as `probe_batches`, and
`repetition_selection`. The verifier charges the full time including
discarded extremes. A step can be limited by the remaining quota even
when it leaves some operations unused.

Each diagnostic cycle with replayable v4 storage adds
`storage_calibration` in workload order. Each row includes the target,
number of probes, last three durations in acquisition order, operations
per final probe, total setup time (ramp and probes, excluding the initial
sync), projected and selected operations, budget flag and selection.
`target` uses the rounded projection. `phase_limit` means the projection
reached the operation ceiling. `tail_floor` chooses 100 real operations
before warm-up. `slow_tail` keeps a shorter projection and withholds p99.
Earlier versions omit this array. See the
[calibration replay](experiments/2026-12-30-storage-calibration.md).

Starting in storage 3.1.2, `scratch_mount.device` can describe the disk
and optional partition that back the open fixture. Version 3.1.3 also
accepts a whole Linux MD mirror with `name`, `disk_bytes`,
`metadata_version`, `bitmap_chunk_bytes` (null without a bitmap) and
`raid1`, an ordered pair of objects with `extent`, `offset_bytes` and
`usable_bytes`. Each extent has the original disk or partition shape.
The offset is relative to the beginning of that extent. A null device
means the agent could not substantiate a binding. It prevents a direct
storage comparison even if the mount options are known.

For these versions, `undersampled_storage_tails`
counts distinct QD1 p99 keys with fewer than 100 operations per
repetition in any measured pass. `unresolved_storage_tails` counts
keys with a zero rank time. The sets can overlap. Each issue prevents
comparison of that series and the aggregate retention estimate.
Category coverage includes each affected reference key once, even
when no cycle published it. Unaffected metrics retain their diagnostics.
The score card keeps its original arithmetic. A separately counted
`unresolved_storage_targets` is the number of measured module attempts
without a verified binding to the storage device.

For legacy signatures covering private mount data, an interface name that
contains a hardware address or [recognised container output](PRIVACY.md#container-diagnostics),
the CLI and API withhold raw bundle export. Verify the original file locally
or use a redacted view.

```bash
darcbench verify bundle.json
darcbench verify bundle.json --events events.ndjson --json
```

Use `Bundle::from_json` to read signed source files. The CLI, index, private
client and batch reader check that the complete JSON survives the typed
round trip. Key order, whitespace, escape spelling and equivalent floating
point spellings can vary. Duplicate keys, discarded fields, private values
that would be silently redacted, defaulted omissions that change the object,
and rewritten timestamps make an input malformed. A newer schema may
require a newer reader. Keep the original file. The typed
`verify_signature` method cannot detect fields discarded by another parser.
The private server additionally requires the exact compact redacted encoding.

The local agent reads large regular files with `Bundle::from_json_file`.
For files of at least 4 MiB it can decode the agent's indented and compact
JSON one module at a time, keeping the typed results in memory. This
includes the single trailing line feed that the CLI writes to stdout.
The reader uses this shortcut only if it reproduces **every byte** on a
second pass over the same open file, including the line feed if present.
It keeps the normal JSON nesting limit. An unusual layout, a module or
envelope at the 2 MiB working limit, or a byte mismatch triggers the ordinary
`Bundle::from_json` checks. These thresholds limit the optimisation.
Other encodings can still use more memory. Both readers require a
separate signature check.

In Rust, `ModuleResult.context` uses `ModuleContext`. Convert a
`serde_json::Map<String, Value>` with `.into()` in either direction.
The wire field remains a JSON object. The reader stores recognised
`calibration_probes` batches in numeric arrays and preserves each original
JSON number, including integer and fractional timers. It keeps unfamiliar
layouts and additional fields in full. Serialisation reads these arrays
directly. The verifier can inspect an individual trace without building
the complete probe table. Reading the entire table as JSON builds it on
demand.

Long runs often repeat the same nested settings in each cycle. When
recording attempts or reading a bundle, the agent can share storage for
equal arrays and objects from the same module and version in the previous
cycle. It checks at most 16 earlier attempts. It compares the contents
of each field, including the sign of a floating-point zero. Every attempt
retains its own calibration traces and measured samples. Editing a shared
field makes a private copy. The signed output still contains each result
in full, so memory and file sizes can grow with the number of cycles.

Verification separates the signature, measurement evidence, recomputed
score card and verdict. `score_card_matched` checks the declared model
against the reported metrics. Its value is null for an unsupported model.
`score_card_mismatch_field` names the first differing card field. A match
can coexist with `evidence.consistent=false`, for example if telemetry
coverage is impossible. For compatibility, `scores_recomputed_match` still
requires both checks when the model is known. The older
`score_mismatch_field` names the first mismatch across both checks, with
evidence first. Either failure produces the same protocol reason.

`evidence.cpu_allocation_gaps` counts explicit failures to read worker
parallelism, quota and affinity. `evidence.system_inventory_gaps` covers
other required reads. Kernel release, CPU counter scope, memory and
cgroup headroom are shared. Disk inventory applies to measured
`storage.mixed` attempts and network interfaces to measured
`network.transfer` attempts. Each field counts once across cycles.
Historical omissions alone are not failed reads. The absence of a web
listener does not imply a missing hardware observation.

An affected module loses its cross-cycle retention estimate. This also
withholds aggregate retention and its sensitivity analysis. Independent
modules retain their own estimates. Missing information makes a pair
uncertain unless an observed conflict rules it out. The original
measurements and arithmetic remain available.

The optional log check reports `event_log.consistent` and, on success,
the event count, signed prefix length and whether telemetry was recomputed.
A consistent log can document a cancelled or invalid result. The signature
associates the evidence with a key. A key holder can still fabricate evidence.

With `verify --require-complete`, supply `--events` explicitly. This option
adds a `completion` field to verification JSON. If the usual verification
fails, the exit status remains 3 and `completion` is null. A read or parse
error still exits 1. For a verified recording, success produces
`{"passed":true,"failure":null}` and exit 0. An unmet requirement gives
exit 4, `passed:false` and a `failure` object with one of these reasons.

| Reason | Meaning |
| --- | --- |
| `unusable_run` | The run did not complete or its signed verdict was Invalid. |
| `early_stop` | The run recorded a stop reason. |
| `cycle_count` | The plan or results are empty, a pass is incomplete, or the number of passes is incompatible with the mode. |
| `plan_mismatch` | The module, revision or cycle differs from the recorded plan. |
| `module_status` | The attempt was degraded, skipped, cancelled or failed. The object includes its `status`. |
| `module_error` | An attempt recorded an error. |
| `metric_catalogue` | The metric keys, units or directions differ from the current catalogue. |
| `unconfirmed_score` | The reader could not confirm the score from checked evidence. |
| `unconfirmed_contract` | Workload contract coverage is incomplete. |

Attempt-specific reasons include `index`, the zero-based position in the
bundle's `modules` array. This requirement covers all recorded cycles,
including those outside the scoring window. Metrics defined as summaries
can satisfy the catalogue. The check leaves the original verdict, signed
files and eligibility for comparison unchanged.

### PostgreSQL timing

For `database.oltp` 2.0.0 and 2.1.0, `report --diagnostics` can add
`diagnostics.cycles[].pgbench_timing`. The checked recording projection
exposes the same array under `results[]` for that module and cycle.
Each row represents one verified scheduled phase, `read` or `write`.
An absent array means no supported timing summary is available. Older
agents omit the field. Interrupted attempts use a separate projection.

| Field | Meaning |
|---|---|
| `clients`, `offered_tps`, `transactions` | Configured client count and aggregate target, followed by the number of recorded transactions. |
| `scheduled_us`, `lag_us`, `after_dispatch_us` | Integer sums in microseconds. The last two sum to the first. Concurrent latencies overlap in wall time. |
| `p95` | Three separate nearest ranks with the same field names and units. Null below 20 transactions. |
| `reported_lag_ms`, `tolerance_ms`, `generator_saturated` | Rounded mean lag from pgbench, the limit and the result of comparing them with strict `>`. |

Divide the sums by `transactions × 1000` for means in milliseconds.
Lag share divides `lag_us` by `scheduled_us`. Derive each transaction's
time after dispatch before ranking. Means from the trace can differ
slightly from the rounded summary. Use the recorded summary for the
warning. No transaction rows enter the browser projection.

### Score breakdown

```sh
darcbench report RUN_ID --score
darcbench report RUN_ID --score --json
```

The derived JSON schema is `darcbench.score-breakdown/1`. It identifies
the checked recording with `run_id`, `bundle_digest`, `events`, `profile`,
`state` and `local_verdict`. It also includes `conditions`, aggregate
`evidence` counts and `telemetry_recomputed`. The agent checks the original
model against the signed card. An interrupted or invalid result, an
inconsistent log or an unsupported model returns 3 with no score output.
Missing files and state access failures return 1.

`breakdown` contains the model, reference, selected cycle, coverage,
categories and applications. Each participating category includes a
sorted list of anchored metrics. With no contributing category,
`before_stability`, `uncapped_total`, `cap` and `total` are all null.
A zero-weight diagnostic category can still be present. The
[scoring rules](SCORING-SYSTEM.md) define the individual weights,
stability inputs and threshold for each kind of application score.
The output contains performance data. Keep it private like the original.

`report RUN_ID --sheet` applies the same checks and exit statuses as
`--score`. The standalone HTML uses rounded numbers. It counts warnings
across the recording and degraded inputs in the scored cycle. For timed
cycles, the closing-to-opening comparison uses the same complete windows
and workload checks as the diagnostics. Missing evidence stays unavailable.
Keep the signed files for verification. The sheet itself is unsigned.

### Individual repetitions

```sh
darcbench report --samples cpu.mixed/integer_sort.multi
darcbench report RUN_ID --samples cpu.mixed/integer_sort.multi --cycle 3 --json
```

Select a completed or degraded measurement by its exact module ID, key
and zero-based cycle. The default is cycle 0. A missing selection never
falls back to another cycle. The original bundle and full event log
must be readable. The agent checks the signature, all events, measurement
evidence and score reproduction before returning any observations.
Incomplete or invalid recordings can have finished measurements worth
examining. The CLI exits 3 for those recordings, even when it prints a
series. A missing series or inconsistent log also returns 3 with no data.
Missing files and state access failures return 1.

The JSON projection `darcbench.samples/1` identifies the recording with
`run_id`, `bundle_digest`, `events`, `state` and `local_verdict`. It gives
`module`, `module_status`, `metric`, `cycle`, `unit`, `direction`,
`median` and `n`. A summary-only metric has `summary_only: true` and an
empty `samples` array. Its count and median are the recorded summary.

Otherwise each row in `samples` preserves the original order, `rep`,
`value` and `duration_ms`. Repetition numbers can restart after warm-up.

- `role` is `warmup`, `unsuccessful` or `measured`. Only measured rows
  count towards `n`. Network, Web, PHP and Node workloads can preserve a
  failed attempt as zero. A zero in a different workload can be a real
  observation.
- `mad_flag` applies the modified Z-score screen (absolute value above
  3.5) to the contributing rows, recomputing positions to accommodate
  older index conventions. Fewer than four contributing values or a
  median absolute deviation at or below floating-point epsilon produce
  no flags. A flag never removes a row.
- `median_without` is the median of the other contributing values in
  the same unit. It is null for excluded rows and when only one value
  contributes. Each omission starts from the full series. This
  sensitivity check leaves the estimates, adaptive sampling decisions
  and score intact. It is descriptive and supplies no confidence level.

The view accepts up to 512 retained rows per metric and refuses larger
series intact. For unsupported historical fields, inspect the original
evidence. The [samples endpoint](API.md) and terminal use the same
projection. The projection carries no signature of its own.

### Recording timeline

`report [run_id] --timeline --json` emits one `darcbench.timeline/1`
object after checking the recording. It includes `run_id`, `profile`,
`state`, `local_verdict`, `conditions`, `events`, `bundle_digest`,
`telemetry_recomputed` and `timeline`. The last field is null for zero
ticks or when historical telemetry cannot be recomputed. A checked
interruption can have observations and still return exit status 3.
An integrity failure yields no view. This derived output is unsigned.

The timeline has `ticks`, `duration_ms`, `window_ms`, `longest_gap` and
`windows`. The window width in seconds is the larger of five and
`ceil(duration_ms / 96000)`. Window zero starts at zero. Each subsequent
window starts at its index times the width. An event at a boundary
belongs to the window beginning there, except that the last window
includes the run endpoint. Keep every window, including empty ones.
The first longest interval between adjacent emissions has `start_ms`
and `end_ms`. It is null for a single tick. Setup and shutdown gaps
are excluded.

Each window gives `ticks`, nullable `first_ms` and `last_ms`,
`partial_margin_ticks` and `cycle_ticks`. The signed cycle ranges
use tick indices. `first_cycle` and `last_cycle` are the zero-based
extremes of observed cycle membership, both null if none. Intervening
cycles may have no observations. Non-cycling runs have no cycle ranges.

To find short peaks inside a wide window, use
`darcbench report --timeline --external-above 4`. Here `4` selects
observations above four percent of total host CPU. Choose a finite
percentage from 0 to 100. The filter compares unrounded observations.
It leaves the run, scores, safety thresholds, time windows and exit
policy unchanged.

With this filter, a non-null timeline includes an `external_cpu` object.
`above_pct` is the selected threshold. `available_ticks` counts readings
where both host and residual CPU are available. `above_ticks` counts the
subset strictly above the threshold. Missing values, equal readings
and readings below the threshold end a group. `total_groups` counts all
such groups. The `groups` array retains the first 256 in recorded order.
Use `total_groups - len(groups)` to count groups outside that array.

If the first occurrence of the highest reading in the entire recording
falls after those 256 groups, `unlisted_maximum` gives its one-based
`group_number` and the complete `group` with the fields below. This group
already contributes to the totals. The field is absent if the highest
reading appears in the list or no reading exceeds the threshold. Equal
maxima always select the earliest tick. Older agents may omit the field
even when a later group contains the highest reading.

Each group reports inclusive, zero-based telemetry indices `first_tick`
and `last_tick`, their emission times `first_ms` and `last_ms` since the
run began, and the largest separation `max_gap_ms` between adjacent
readings in the group (zero for one reading). `peak_pct`, `peak_tick`
and `peak_ms` describe the first highest observation. `peak_cycle` is the
zero-based cycle covering that tick, or null outside the recorded cycle
ranges. Groups can cross window and cycle boundaries. Gaps remain
unsampled even when the adjacent readings belong to the same group.
Residual activity is host-wide. Its timing alone cannot identify a
process or establish the cause of a slower repetition.

An optional `cycle_rss` compares the agent's sampled resident memory
across cycles. `cycles` counts the signed windows. `group_cycles` is the
integer part of `cycles / 3`. For each cycle take the minimum RSS inside
its signed tick range. `opening_mib` and `closing_mib` give the median of
these minima for the first and last groups respectively. For an even
group average the middle pair. `min_ticks` and `max_ticks` give the range
of reading counts across all cycles. The ordinary time windows retain
any ticks recorded between cycles.

This comparison requires at least nine cycles, at least three ticks
per cycle and an RSS reading on every in-cycle tick. The run must have
completed without an early stop and each cycle must contain all the
planned attempts in order with completed status and no recorded error.
A gap in the middle also withholds the comparison. The values are
descriptive and have no effect on scores, calibration or eligibility.

Each of `cpu_busy_pct`, `cpu_external_busy_pct`, `cpu_steal_pct`,
`cpu_freq_mhz`, `cpu_temp_c`, `cpu_critical_margin_c` and `agent_rss_mib`
has its own count `n`, `min` and `max`. A field with no readings is null.
Unavailable CPU deltas do not contribute zeros. Partial sensor coverage
can limit a margin even when its count matches the window tick count.
Event times are monotonic milliseconds since the run began. A counter
delta is assigned at emission even if it spans a window boundary.

## Result states

| State | Meaning | Rankable in the protocol |
|---|---|---|
| `Local` | Local result without a stronger claim | No |
| `SelfReported` | Signed result without a qualifying server verdict | No |
| `Validated` | Server confirmed a calibrated standard total and required checks passed | Yes |
| `Verified` | Validated with additional server-issued evidence and a known build | Yes |
| `Official` | Verified under controlled provisioning | Yes |
| `Partial` | Missing required evidence or other quality limitations | No |
| `Custom` | Non-standard module selection or parameters | No |
| `Invalid` | Fatal validation failure | No |

The rankable tiers describe the protocol design. This candidate uses an
uncalibrated model and offers no public ranking service.

## Retention

Standalone pruning is explicit. Preview the same policy before confirming it.

```bash
darcbench prune --older-than-days 90 --keep-last 50
darcbench prune --older-than-days 90 --keep-last 50 --confirm
```

- Supply at least one positive limit. The CLI rejects a missing policy or zero.
- Either condition selects a run. The age threshold uses finish time. The
  count window orders all runs by descending finish time with run ID as
  the tie-breaker.
- The agent checks the selected state, signatures, local signing identity,
  timestamps, verdicts and bundle digests before deletion. An incomplete
  index or a failed ownership check can block confirmed pruning.
- Pruning retains `Invalid` runs as evidence even when the policy selects them.
  Full [state removal](INSTALLER-AND-DISCOVERY.md#state-and-removal) is a
  different operation and can remove those runs.
- A deletion removes only inspected artifacts, with the bundle last. The
  corresponding index entry is removed after the directory disappears.
  A filesystem error can leave a partial removal. Review the reported failures.
- If removal succeeds but the index update fails, the JSON report lists
  the run under both `removed` and `failed`. Its artifact sizes contribute
  to `bytes_freed`. Text and JSON return exit status 1 for any item failure.
  Run `darcbench status` to reconcile the index before retrying.
- After pruning, new dashboard requests cannot retrieve the deleted runs
  from a live replay buffer. A failed initial save leaves its only copy in
  memory for recovery while the process remains alive.

The original design keeps rescoring separate from the signed evidence and
distinguishes public report withdrawal from evidence retention. Future public
publication is discussed in [Public results](PUBLIC-RESULTS.md).
