# Agent HTTP API

**Base:** `http://127.0.0.1:7842` · **Version:** `v1` in the path
**Implementation:** `crates/darcbench-agent/src/server.rs`

## Authentication

By default each `serve` process generates a 256-bit bearer. Treat its
startup URL as a secret. The URL contains a `#token=` fragment that
the browser excludes from HTTP requests. Fixed credentials supplied
through `--token-file`, `--token` or `DARCBENCH_TOKEN` stay out of the startup URL.
In `serve --json`, `token_generated` distinguishes these cases.
The bearer remains reusable until the process exits. Restarting with
the same configured value reuses it.

| Presented as | Capability | May mutate |
|---|---|---|
| `Authorization: Bearer <token>` | Header | ✅ |
| `Cookie: darcbench_session_<id>=<session-secret>` | Ambient | ❌ |
| Legacy `?token=<token>` query | Ambient | ❌ |

Preflight, starting a workload and cancellation require the bearer
header. Event streams accept the read-only cookie. A legacy query
can leak a reusable bearer to access logs. Use the header for API
clients. The server grants no cross-origin access through CORS.

## Error model

```json
{ "code": "run_in_progress", "message": "...", "detail": "run_fbf979..." }
```

Clients branch on `code`, never on `message`.

| Code | HTTP | Meaning |
|---|---|---|
| `unauthenticated` | 401 | Missing or invalid token |
| `csrf_protection` | 403 | Mutation attempted with cookie/query auth |
| `unknown_run` | 404 | No such run |
| `invalid_run_id` | 400 | Malformed run id |
| `invalid_prefix` | 400 | Malformed `X-Forwarded-Prefix` on session creation |
| `invalid_run_request` | 400/413/415/422 | Malformed, oversized, unsupported or unrecognised JSON input |
| `invalid_module_id` | 400 | Malformed module id |
| `unknown_module` | 400 | Module not in the allow-list |
| `unknown_profile` | 400 | Unrecognised profile |
| `profile_unavailable` | 400 | Profile has no implemented modules |
| `duplicate_module` | 400 | A module is listed twice |
| `custom_modules_required` | 400 | The custom profile needs an explicit module list |
| `fixed_preset` | 400 | `standard_local` accepts no module list |
| `local_preset_unavailable` | 400 | This build lacks a module of `standard_local` |
| `module_not_read_only` | 400 | A listed module writes, and the profile is read-only |
| `module_not_cycle_safe` | 400 | A listed module cannot repeat in Endurance |
| `duration_not_supported` | 400 | The profile does not repeat, so it takes no duration |
| `invalid_duration` | 400 | Duration outside the accepted range |
| `run_in_progress` | 409 | Another run is active |
| `run_incomplete` | 409 | Run has not finished |
| `run_finished` | 409 | Cancellation of a run that has already finished |
| `state_busy` | 409 | The operation cannot share the agent state with a run, history check or cleanup |
| `legacy_private_inventory` | 409 | A historical signature covers private mount data or a hardware address, so the bundle is not served |
| `legacy_private_diagnostic` | 409 | A historical container error can contain private output. Use the review or HTML summary |
| `replay_unavailable` | 410 | Requested SSE position evicted |
| `unreadable_comparison` | 422 | A bundle to compare is unreadable or not validly signed |
| `internal` | 500 | Agent could not complete the request |
| `preflight_failed` | 500 | The machine could not be inspected |
| `event_log_unreadable` | 500 | The bundle is readable, its event log is not |
| `agent_stopping` | 503 | The agent is shutting down |

## Endpoints

### `GET /healthz` — unauthenticated
```json
{ "status": "ok", "agent_version": "0.3.0-rc.3" }
```

### `GET /api/v1/meta` — unauthenticated

This endpoint advertises capabilities and listener scope without
inventory. The dashboard shell and assets are also public.

```json
{
  "product": "DARCBench", "agent_version": "0.3.0-rc.3",
  "protocol": "darcbench.events/1", "bundle_schema": "darcbench.bundle/1",
  "scoring_model": "dbs/0.3.0-dev", "scoring_calibrated": false,
  "authentication_required": true, "loopback_only": true
}
```

### `POST /api/v1/session`

Authenticated readers can obtain a separate process-wide read secret
in an HttpOnly cookie with SameSite Strict and a 24-hour maximum age.
The UI exchanges the bearer, retains it in memory for actions and
removes the fragment from the address bar. The validated forwarded
prefix controls cookie scope. A restart invalidates the session.
Browsers share cookies between ports of one host, so the cookie name ends in
an identifier of the serving process. Two agents behind two tunnels to
`127.0.0.1` keep separate sessions.

`Secure` is added only when the browser reached the agent over TLS, as reported
by a terminating proxy's `X-Forwarded-Proto`. The agent itself always speaks
plain HTTP, so keying `Secure` off the bind address instead would make the
browser silently discard the cookie - and the SSE stream, which can only
authenticate by cookie, would fail with 401 on every non-loopback deployment.

### `GET /api/v1/inventory`

`?include_sensitive=true` requires both a loopback bind and the bearer
header. A tunnel or proxy to loopback preserves that listener scope.
Cookie and query access alone always receive redacted fields.

```json
{ "inventory": { "platform": {...}, "cpu": {...}, "memory": {...},
                 "storage": {...}, "network": {...}, "software": {...},
                 "gaps": [] },
  "memory_capacity": { "visible_total_bytes": 8589934592,
                       "cgroup_status": "limited", "cgroup_limit_bytes": 268435456,
                       "cgroup_remaining_bytes": 134217728, "headroom_bytes": 134217728 },
  "redacted": true, "performance_digest": "sha256:..." }
```

The worker plan uses `cpu.logical_cpus`. The number of CPUs allowed to the
coordinator is `cpu.affinity_cpu_count`. The scope of system counters is
`cpu.proc_stat_cpu_count`. The tightest visible quota in CPU equivalents is
`platform.cgroup_cpu_limit`. Check `platform.cgroup_cpu_budgets` for periods
and burst allowances and `gaps` for failed reads. Only an empty array
establishes no visible finite quota. The local comparison marks an explicit
quota or affinity gap as unknown unless another issue rules out comparison.

`memory_capacity` is also available from `inspect --json` and `doctor --json`.
When Linux software RAID is visible, `inventory.storage.md_raid` reports
counts of `arrays`, `checking`, `rebuilding`, `degraded` and `unknown`.
A single array can contribute to multiple counts. `mismatch_reports` counts
arrays with a positive observed mismatch counter and is omitted when none
was observed. `doctor --json` exposes the same snapshot as `md_raid`,
or null when the inventory has no MD data.
In this example procfs exposes 8 GiB and a visible cgroup caps the process
at 256 MiB. The tightest remaining allowance is 128 MiB. Different
ancestors can determine the cap and the remaining allowance.
`headroom_bytes` takes the smaller of MemAvailable and the remaining
allowance, before benchmark reserves. This snapshot can change between
requests. A known zero and a null observation have different meanings.
The cgroup status is `limited`, `no_visible_limit`, `unresolved` or
`not_recorded`. A known cap can coexist with null remaining capacity.
An unresolved limit or missing required usage leaves headroom null.

### `GET /api/v1/profiles`

```json
{ "profiles": [ { "key": "quick", "standard": true,
                  "nominal_minutes": [3, 6],
                  "modules": ["cpu.mixed", "memory.bandwidth",
                              "storage.mixed"],
                  "available": true } ] }
```

### `GET /api/v1/modules`

Full manifests: safety class, dependencies, `max_bytes_written`,
`max_network_bytes`, cleanup, validation conditions, limitations, comparability
fields, stability bound.

### `POST /api/v1/preflight` and `POST /api/v1/runs`

Both routes require the write credential and accept the same JSON object.
Preflight returns the checks and estimated resource budgets without starting
a run. Launch repeats preflight with current resources. The only fields are
`profile`, `modules`, `force` and `duration_minutes`. The agent rejects unknown
or duplicate fields with HTTP 422 before it resolves defaults. For example,
`durationMinutes` cannot accidentally request a full hour of Endurance.

Omitting `profile` selects Quick. The profile key `standard_local` runs the
local subset at Standard sampling depth without external transfer. The
result records a Custom run and the Standard workload.

```json
{ "profile": "quick", "force": false, "duration_minutes": null }
```

An explicit `modules` selection makes an accepted run `Custom`. The
`standard_local` preset has a fixed module selection. The `force` flag can
override preflight warnings. Blocking findings always prevent a run.

`system.listener_coverage` warns that the TCP listener inventory is
incomplete. A load test requires review even when no web port was found.
The separate `system.production` finding identifies observed production
signals. Both findings can occur together.

`duration_minutes` overrides how long a cycling profile — today only
`endurance` — keeps repeating its module set, and forces the run to `Custom` for
the same reason: two endurance runs of different lengths have been given
different amounts of time to decline, so neither ranks against the other. The
module set still comes from the profile that was named, so a shorter endurance
run is a shorter *endurance* run. Values outside 2…1440 are rejected with
`invalid_duration`; the ceiling exists so a mistyped value cannot hold a machine
at full load for a week.

`202 Accepted`:
```json
{ "run_id": "run_...", "profile": "quick",
  "modules": [{"id": "cpu.mixed", "version": "4.0.0"},
              {"id": "memory.bandwidth", "version": "4.0.0"},
              {"id": "storage.mixed", "version": "4.0.0"}],
  "events_url": "/api/v1/runs/run_.../events" }
```

### `GET /api/v1/runs`, `GET /api/v1/runs/{run_id}`

Summaries include state, progress based on completed modules, total score
and result state. If the writer cannot sync the parent directory after
publishing the artifacts, its live summary includes
`"durability_unconfirmed": true`. Copy the evidence to reliable storage
before a restart. This process-local warning is absent from index-only
summaries. Absence gives no guarantee of crash recovery.

The agent caches up to eight published runs, newest first. It counts
the size of each signed `bundle.json` against a 16 MiB budget and skips
entries that do not fit. A summary without a working index entry or
with a durability warning can exceed the byte budget within the eight
slots. Active runs and unpublished failures stay available independently.
This [cache budget](experiments/2026-12-30-history.md#completed-runs)
does not limit total process memory or remove any files.

After eviction a detail request can return `"last_seq": null` even in
the original process. Resume from the last contiguous SSE event ID.
The agent can read the signed recording from disk on reconnect.

If publication failed before the rename, a running agent can still hold
a signed diagnostic bundle. Read `unsaved_run_ids` from the active view,
then use `GET /api/v1/runs/{run_id}/bundle` for each ID while the agent
is idle. These downloads use the normal authentication and redaction
checks. They disappear on process exit. A saved refusal or a sync warning
after publication does not add an ID to this list.

The default list keeps the original response. It merges this process's
recent runs with up to 200 index rows, de-duplicates by run ID and excludes
stale file references. Two read-only views address separate needs.

| Request | Response |
|---|---|
| `GET /api/v1/runs?view=active` | `runs` contains zero or one nonterminal summary. The optional `unsaved_run_ids` lists signed failures held in memory, newest first. No index reads or historical file checks. |
| `GET /api/v1/runs?view=saved&limit=50` | `runs` contains saved summaries in finish order, `skipped` counts unavailable rows on this page and `next` is a continuation or `null`. |

For saved history, pass the returned `next` unchanged as the URL-encoded
`after` query parameter. Stop at `null`, even if an earlier page had no
visible rows. The limit is a decimal integer from 1 through 200, default
50. It bounds index rows considered for display. The reader looks ahead
one row to detect the end. It never parses full bundles to list a page.
Missing or changed artifacts and unreadable summaries consume a slot.
The list and single-run summary check file metadata against the indexed
copy. A changed file drops out of the list and its summary returns
`404 unknown_run` until the index is refreshed. Run `darcbench status`
when idle or restart the dashboard to reconcile a restored file.
Reopen the recording to verify the underlying evidence.

A malformed sort key at a required page boundary or an unavailable index returns
`503 history_unavailable`. Invalid view combinations, continuations or
limits return `400 invalid_page`.

The saved view uses decreasing finish time at full recorded precision,
then increasing run ID for ties. A new result above the cursor or removal
of the anchor leaves the next position intact. This is a live index.
Refresh from the first page to see new runs, moved rows or deletions.
The dashboard keeps the current page and up to two selected summaries so
the two runs can come from different pages. Opening a recording or
comparing results rechecks the underlying evidence.

Treat `score.final` as the arithmetic step. Wait for the terminal state
and verdict before displaying the result. A later cancellation, failed
publication or invalidation can withdraw those figures. The active and
saved summaries and each comparison side withhold `total_score` for an
interrupted or invalid run. Treat a missing value or `null` as unavailable.
The original signed score card and stream remain available for audit
when their files were successfully published.

### `POST /api/v1/runs/{run_id}/cancel` — mutating

Cooperative. The run reaches `cancelled` and still produces a bundle, marked
`Invalid` with an `Interrupted` reason. A finished run answers `run_finished`,
including one from an earlier process.

### Reading history during a measurement

Checking a recording can use a full CPU core. The agent counts its own
CPU time separately from external load. To avoid measuring its own history
reader, the agent uses a shared file lock for heavy work on saved results.
The same state directory uses an exclusive lock for runs and pruning.
Authentication and run ID parsing precede the lock check.

The review, recording, comparison, bundle and HTML routes can return
`409 state_busy` before doing that work. The same applies to `events`
when it needs disk replay. A new run can return the same code while
verification is underway. Wait for the current operation to finish and
retry explicitly. Listing summaries, following live events, checking
progress and cancelling a run remain available.

Within one server process, heavy history requests wait their turn to
prepare a response. Reviews, score and sample views, comparison, bundle
downloads, HTML reports and the initial verification for disk replay
share one slot. A disconnected client leaves the slot occupied until
its current verification finishes. Large concurrent requests may take
longer. The [local comparison](experiments/2026-12-30-history.md#simultaneous-readers)
quantifies the effect on memory and latency.

The server releases the lock and slot before sending the response.
Slow readers can still retain encoded response bytes in memory. Each
batch of saved events takes a new lock. If a run starts between batches,
delivery can end early. Check for `run.completed` and resume after the
run using the last contiguous event ID. Clients should close a failed
EventSource to avoid repeatedly reconnecting during measurement.

### `GET /api/v1/runs/{run_id}/events`

SSE. See [REALTIME-PROTOCOL.md](REALTIME-PROTOCOL.md). Honours `Last-Event-ID`.

### `GET /api/v1/runs/{run_id}/recording`

Authenticated SSE for a saved run. The agent checks the signed bundle and
the entire event log on disk before sending any event, even while it has
a live handle. The stream ends at the last saved event. The same exclusive
`Last-Event-ID` or `?last_event_id=` cursor applies as on `/events`.
A run without a readable published bundle returns `404 unknown_run`. A
readable signed bundle with a missing or inconsistent log returns
`500 event_log_unreadable`. A later I/O or integrity failure interrupts
delivery. Require a contiguous sequence through `run.completed` before
using the review. Retain the original files for offline verification.

Saved runs with a [recognised historical container error](PRIVACY.md#container-diagnostics)
return `409 legacy_private_diagnostic` on `/bundle`, `/recording` and
replay from disk via `/events`, including cursors past the error. The
server cannot edit those bytes while preserving the signed evidence.

### `GET /api/v1/runs/{run_id}/review`

Authenticated read-only JSON for the history tab. The agent opens the
published files even for a run still in memory. It checks the bundle
signature, reads the entire event log, checks measurement evidence and
reproduces the score card with the declared model. It returns the view
only after all those checks succeed. A fresh request starts the checks
again, even for a previously reviewed run.

The `darcbench.review/1` projection carries the run ID, event protocol,
bundle digest, event count, profile, timing, versions, preflight,
recorded and locally recomputed verdicts, evidence counts, comparison
coverage, and whether telemetry could be recomputed. Failed and cancelled
runs can still be reviewed. No score is published by this endpoint.
The projection replaces recognised historical service output in
`module.failed` milestones with a fixed notice. The sequence, module,
time and fatal flag are preserved.

- `conditions` is also available in `report --diagnostics`. It carries
  `workload_profile`, `cycle_target_minutes`, the recorded `duration_ms`,
  `guard_messages`, the distinct `guard_limits` and a nullable `stop_notice`.
  Clients should tolerate older responses without this object. An unknown
  historical workload or an absent target is null. The request is a budget
  for whole cycles, so elapsed time can be shorter or longer.
  Guard categories are `external_load`, `container_load`, `interpreter_cpu`,
  `md_raid` and `other`. The count includes duplicates. A stop notice can
  be `write_allowance` or `other`. These fields never include the original
  free text. No notice means no recorded reason. An empty list cannot
  prove that all guards ran.
- `results` contains each completed or degraded result by cycle. Each
  metric includes its key, direction, unit, median and `summary` fields
  `n`, `cv` and `ci95`. `settings` indicates whether the display settings
  match the first observation of this module. A change suppresses its
  descriptive drift. Full comparison eligibility is checked separately.
- Optional `interrupted_attempts` carries observations outside `results`.
  Each row has a `module`, zero-based `cycle` and `status` of `failed` or
  `cancelled`. None contributes a metric. PostgreSQL rows carry `phases`
  with `key`, `transactions` and `value` (tx/s for throughput, ms for
  scheduled mean latency). The nullable `stop` identifies a recognised
  stage, nullable exit code and `no_space_reported` flag. Cache rows count
  `rate_windows` and indicate whether a `latency_probe` was recorded.
  Deployment rows count `builds`, `starts`, `health_attempts` and indicate
  recorded `save` and `load` operations. Network rows retain `bytes_spent`,
  `ceiling_bytes` and nullable `refused_status`. Only supported versions
  with recognised evidence or a recognised stop appear. The count can
  be smaller than `evidence.incomplete_modules`. An absent record cannot
  establish that an attempt cost nothing. The same field is available in
  `report --diagnostics`.
- Optional `interrupted_streams` lists failed and cancelled attempts
  that emitted at least one sample under a recognised schedule. Each
  entry carries `module`, `cycle`, `status`, `warmup_events`, `measured_events`,
  `zero_values`, `last_seq`, `last_metric`, `last_rep` and `last_warmup`.
  `last_seq` locates the last sample in the checked log. `last_rep` is
  zero-based within its series, including warmups. Count zero values
  across both kinds of event. A zero may represent a failed invocation.
  Join with `interrupted_attempts` on module and cycle. One attempt can
  have both kinds of evidence. Neither contributes to `results`.
  The paired CLI check exposes the same rows in `event_log.interrupted_streams`.
- Optional `variation` reports the model's `scored_cycle`, overall
  `median_cv` and `categories`. Each row identifies a `category`, its
  `included_in_stability` policy and recognised `keys` seen in completed
  or degraded attempts. In the selected cycle, `present` counts those
  observed, `with_cv` counts those reporting a coefficient of variation
  and `median_cv` summarises the available CVs as fractions.
  The optional `peak` covers all cycles, breaking ties by earliest
  cycle and then ascending key. It reports `key`, `cycle`, `cv`,
  `degraded` and `summary_only`. A null median or peak means there
  was no eligible observation for that statistic. The same object
  appears in `report --diagnostics`.
- Optional `cycle_dips` matches `diagnostics.cycle_dips` in
  `report --diagnostics`. The [cycle comparison](BENCHMARK-METHODOLOGY.md#performance-dips-by-cycle)
  exposes `opening_cycles`, `later_cycles`, `threshold` (0.95) and `rows`.
  Each row reports `key`, `opening_median` in the metric's original unit,
  `checked`, `below`, `worst_cycle`, `worst_ratio` as a performance fraction,
  and `includes_degraded`. Of the same `checked` cycles, `any_rep_below`
  counts those with at least one low measured repetition and `all_reps_below`
  counts those with every measured repetition low. Thus
  `all_reps_below <= below <= any_rep_below <= checked`. The server uses
  the recorded samples. The compact review allows the browser to check
  the bounds and median counts. Use the recording to check both repetition
  counts independently. The `longest` range contains inclusive zero-based
  `first` and `last` cycle IDs, or null when `below` is zero. Rows include
  eligible series with no dips. Sort by descending count below threshold,
  then ascending lowest ratio and key. The field is absent when no series
  qualifies. Use the same run ID and bundle digest to read the samples
  for the low cycle.
- Optional top-level `memory_plan` gives the common plan for measured
  `memory.bandwidth` cycles at one revision (3.1.2 or 4.0.0). A change in
  sizing inputs, cache domains, review or calibration policy omits it.
  Read `diagnostics.cycles[].memory_plan` for individual plans. Fields are
  `threads`, `single_bytes`, `multi_bytes_per_thread`, `multi_bytes_aggregate`,
  `cache_bytes` per worker, `domain_check_supported` (true here) and
  `cache_review` (null for incomplete coverage). When present the review
  gives `last_level_domains`, `largest_llc_bytes`, `concurrent_llc_bytes`,
  `largest_l2_bytes`, `shared_l2_bytes_per_worker` and the three size flags
  `single_small`, `multi_small` and `cache_may_spill`. The last flags a probe
  strictly larger than the modeled L2 share. No CPU IDs are included.
- Optional top-level `cpu_scaling` covers all matched CPU cycles. It
  contains `workers`, `cycles`, `degraded_cycles` and five `kernels`.
  When the recorded allocation is complete and consistent,
  `affinity_topology` adds `allowed_cpus`, `reported_cores` and
  `includes_siblings`. These describe the visible set, without CPU IDs
  or any assertion about actual worker placement. Each row has `key`,
  `speedup`, `min_speedup`, `max_speedup`, `efficiency` (fraction) and
  `speedup_after_one_replacement` (lower and upper ratios). For eligibility
  and the [sensitivity calculation](BENCHMARK-METHODOLOGY.md), see the CPU
  methodology. The same object appears in `report --diagnostics`.
- A `web.static` 2.2.0 result can include `web_capacity` with the connection
  count and five workload summaries. The fields match `report --diagnostics`.
  `cpu_windows` counts measured windows with a CPU reading. A null
  `cpu_us_per_success` means a reliable cost per response was unavailable.
  The original attempts and module context stay in the signed bundle.
- `telemetry` contains up to 180 recent readings. `agent_rss_peak` and
  `agent_rss_missing` apply to all ticks, including earlier ones.
- Optional [`timeline`](DATA-MODEL.md#recording-timeline) summarizes all
  ticks by elapsed time in up to 96 windows. It matches the object in
  `report --timeline --json`. Its optional `cycle_rss` compares the
  medians of cycle minima for complete runs with sufficient readings.
  Older agents and recordings with no recomputable readings omit
  `timeline`.
- `milestones` retains up to 300 recent log entries. A module completion
  includes only the envelope identifiers, module and status. The chart
  and log windows are independent. Their respective source byte budgets
  are 1 and 8 MiB, with room for a single larger event within the normal
  event size limit. Neither window is a replay stream.

This view omits raw samples, module context and inventory. The original
files are needed for independent checks. A missing or unauthenticated
bundle returns `404 unknown_run`. Missing events, inconsistent evidence
or an unreproducible score card return `409 review_unavailable`. Cursors
are ignored. Use `/recording` for contiguous SSE replay.

### `GET /api/v1/runs/{run_id}/score`

Send a bearer header or a read-only dashboard session cookie. The only
query field is `digest`, the complete `bundle_digest` from the open review.
Encode it as a query parameter, including the `sha256:` prefix. The route
shares the history lock and the single concurrent read limit with
`/review` and `/samples`. It rechecks the signature, measurements, source
score and entire event log on demand. The compact review remains unchanged.

The response is the same [score breakdown](DATA-MODEL.md#score-breakdown)
as `report RUN_ID --score --json`. A valid response may have a null Total
or withheld application scores. Malformed or additional fields return
400. A changed digest returns `409 recording_changed`. Reopen the recording
to review the current result. An inconsistent recording returns
`409 review_unavailable`. A cancelled or invalid result has no score
breakdown and returns `409 score_unavailable`.

### `GET /api/v1/runs/{run_id}/sheet`

Send the same credentials and single `digest` parameter as for `/score`.
The sheet shares its verification, concurrency limits and error responses.
Success returns `text/html; charset=utf-8` containing the same bytes as
`report RUN_ID --sheet`. The dashboard opens a new tab using its read-only
session. The HTML needs no scripts, fonts or styles from the server.
Review the [sharing precautions](PRIVACY.md#linkability) before printing.

### `GET /api/v1/runs/{run_id}/peaks`

Inspect residual CPU activity in a saved recording. Use a session cookie
or Authorization header, with `digest` from the open review and `above`
as a finite percentage from 0 to 100. The dashboard requests this view
only when the operator submits a threshold. The agent rechecks the whole
recording before returning detail.

The JSON response includes `schema` (`darcbench.peaks/1`), `run_id`,
`bundle_digest`, `ticks`, `duration_ms` and the same bounded
[`external_cpu` object](DATA-MODEL.md) as
`report --timeline --external-above PCT --json`. Counts cover the entire
recording. The list contains at most 256 groups in recording order.
When the highest reading first appears in a later group, the optional
`unlisted_maximum` field identifies that group separately. Adjacent
readings can span gaps, and a time match cannot identify the source
of activity.

An invalid digest or threshold gives `400 invalid_peaks`. Repeated
or unexpected parameters also give 400. Reopen the review after
`409 recording_changed`. Missing or inconsistent evidence, a score card
that cannot be reproduced, or no verifiable telemetry timeline gives
`409 review_unavailable`. A busy agent can return `409 state_busy`.
Like the timeline, this view is for diagnosis even when a run is invalid.

### `GET /api/v1/runs/{run_id}/samples`

Send a bearer header or the dashboard session cookie. This route accepts
exactly four query fields from a saved review. It does not accept query
credentials.

| Field | Source |
|---|---|
| `digest` | The review's complete `bundle_digest`, including `sha256:` |
| `module` | `results[].module.id` |
| `cycle` | `results[].cycle`, an unsigned zero-based index |
| `metric` | `results[].metrics[].key` |

The agent checks the complete recording under the same history lock
and concurrency limit as `/review`. It returns the
[individual repetitions](DATA-MODEL.md#individual-repetitions) for one
series, including warm-ups. Select a metric in the saved recording to
request this check on demand. Reading a large recording can take time.

Missing or malformed fields return 400. In addition to the review
errors, the agent can return `404 unknown_series` for an unavailable
selection, `409 unsupported_series` for a series it cannot display
intact or `409 recording_changed` for a digest mismatch. In the last
case, reopen the recording before selecting a measurement.

### `GET /api/v1/runs/{run_id}/bundle`, `GET /api/v1/runs/{run_id}/report`

The signed JSON bundle, and the self-contained HTML report.

### `GET /api/v1/runs/{baseline}/compare/{candidate}`

The agent rereads the two original bundles, verifies each independently
and constructs a temporary index for the pair. The persistent history
cache does not decide comparability. The API uses the same-host policy.
A different inventory or executable hash blocks a match. Missing executable
evidence leaves identity unknown. Each side includes `agent_build_hash`,
the canonical `sha256:` digest claimed in its signed bundle, or `null`
for absent or malformed claims. This field is available on the authenticated
comparison, never in public capability discovery. CLI `compare --scope cross-host`
can permit a different inventory. The example omits some side metadata.

```json
{
  "baseline":  { "run_id": "run_...", "profile": "standard", "total_score": 712.0 },
  "candidate": { "run_id": "run_...", "profile": "standard", "total_score": 688.0 },
  "comparable": false,
  "comparability_status": "incomparable",
  "incomparable_reasons": ["Scored by different models (dbs/0.1.0-dev and dbs/1.0.0). ..."],
  "comparability_unknown_reasons": [],
  "web_latency": { "baseline": null, "candidate": null },
  "metrics": [
    {
      "module": "storage.mixed", "metric_key": "latency_fsync.mean", "unit": "ms",
      "baseline": 0.41, "candidate": 0.82, "ratio": 0.5, "change_available": false
    }
  ],
  "unmatched": ["network.transfer/download.single (baseline only)"]
}
```

Interpret a `ratio` together with these properties.

- **Direction is already accounted for.** A doubled fsync latency gives
  a quotient of 0.5. Eligibility to interpret the quotient is separate.
- **Only cycle 0 is compared.** An endurance run's later cycles measure a
  machine that has been under load for an hour; what a cycling run *retained* is
  already its own published number.
- **Comparability is trivalent.** `comparability_status` is `comparable`,
  `incomparable`, or `unknown`. A known conflict takes precedence over
  missing comparison facts. Both reason lists remain available. The legacy
  `comparable` boolean is true only for `comparable`.
- **Inspect both runs before interpreting a change.** Raw values and their
  arithmetic ratios remain available for investigation. Present directional
  changes only for comparable pairs with `change_available: true` on
  that metric. An independent finding of excessive
  variance, missing metadata or a missing contribution required by that
  profile blocks such a claim even if all modules recorded completion.
  Two Quick runs may both lack Network and Web by design.
- **Web latency requires matching offers.** Each side of `web_latency`
  is null when verified measurements are unavailable. Otherwise it contains
  `offered_rate_per_s`, the fraction `load_share` and the range of successful
  responses per measured window in `successes_min` and `successes_max`.
  Two comparable workloads at the same fraction of measured capacity
  can offer different requests per second. The per-metric flag then
  withholds changes for Web latency. Capacity and other eligible rows
  remain available. The aggregate still describes the relative workload.

Metrics that could not be lined up - present in one run only, or not a positive
measurement in both - are named in `unmatched` rather than dropped. A comparison
that silently ignores what it could not match looks complete while describing a
subset.

For shared modules, the index also checks workload major versions and the
canonical facts declared by each module manifest. A mismatch names the facts
that changed. A historical bundle lacking a checked contract can leave
the status `unknown`. A contradiction in checked facts blocks comparison.
An unreadable bundle or invalid Ed25519 signature returns HTTP 422
(`unreadable_comparison`). Missing run directories return HTTP 404.

## Security headers

Every response carries:

```
Content-Security-Policy: default-src 'self'; script-src 'self';
  style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self';
  connect-src 'self'; frame-ancestors 'none'; base-uri 'none';
  form-action 'none'; object-src 'none'
X-Content-Type-Options: nosniff
X-Frame-Options: DENY
Referrer-Policy: no-referrer
Cache-Control: no-store, no-cache, must-revalidate
Permissions-Policy: camera=(), microphone=(), geolocation=(), interest-cohort=()
```

## Deliberately absent

There is no endpoint that accepts a command, a filesystem path, a URL or a
hostname. Module ids resolve against a compile-time allow-list. See
[THREAT-MODEL.md](THREAT-MODEL.md) (T-AGENT-RCE, T-AMPLIFY).

## Private control plane

The agent's loopback API remains separate. The optional private service uses
its own Unix socket, credentials, routes, rate limits and cursor pagination.
See the [OpenAPI document](../apps/control-plane/openapi.yaml) and
[private deployment guide](../apps/control-plane/PRIVATE.md). There is no
leaderboard or remote command route.
