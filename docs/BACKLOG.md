# Backlog

Items not scheduled into a specific phase, or discovered during implementation.
Ordered roughly by value. Phase-scheduled work is in [ROADMAP.md](ROADMAP.md).

## Correctness and methodology

- [ ] **Establish how much the loopback Web metrics measure local copying.**
      The [field archive](FIELD-EVIDENCE.md) reports 75 GiB/s for a large
      local object on one host. Compare independent load generators with
      repeated local runs at matched response sizes and concurrency.
      Record CPU, memory, connection and request-rate evidence. Isolate
      routing effects before proposing new weights. The weak-link cap
      applies to the total. It cannot bound a single category.
- [x] ~~A dispersion metric was judged for dispersing.~~
      `network.transfer/tcp_connect.jitter` is a spread. The module already
      exempted it from its own stability warning, with the reasoning written
      beside the exemption — but `validate.rs` applied a blanket
      `MAX_ACCEPTABLE_CV` to every metric and knew nothing about it, so a
      healthy standard run came back `ExcessiveVariance` on the one metric whose
      variance is the measurement. `Partial` is not rankable, so ordinary
      internet jitter made a machine unrankable. `Metric::measures_dispersion`
      now carries the exemption into the bundle, as a property of the metric
      rather than a second list in the validator — only the module knows what it
      measured. Verified on real runs: jitter CV 0.80 then 0.90, and
      `network.transfer` is no longer a verdict reason.

- [x] Report variation by category, including the peak series in
      earlier and partial cycles. See [the reading guide](READING-A-REPORT.md).
- [ ] Evaluate a per-category stability multiplier on a physical corpus.
      A single median can hide one highly variable subsystem.
- [ ] **Validate category weights against real application benchmarks.** They are
      currently reasoned, not fitted. Any change is a scoring major bump.
- [ ] **Fit `cv_ceiling` and `weak_link_cap_factor` to a real corpus.** Both are
      published judgement calls today.
- [x] Bounded dynamic repetition for CPU and memory in standard and deep.
      Only unstable metrics get a second batch. Keep both batches and publish
      initial dispersion alongside the final statistics.
- [ ] Validate the sampling policy on repeated physical hosts. Extending
      I/O workloads would require separate disk, traffic and runtime budgets.
      [Adjacent cycle windows](experiments/2027-01-02-cycle-windows.md)
      test sensitivity within a single CPU or RAM recording. Independent
      runs on multiple physical hosts are still needed.
- [ ] Validate alternate working-set rules against measured cache and
      NUMA topology. The current memory plan already records eligible
      cache domains and flags limited coverage. Check both the serial
      and the distributed working sets before changing the plan.
- [x] Report short-run storage write retention, including sensitivity
      to the choice of opening and closing windows on Quick. Full SSD
      preconditioning remains outside the default write budget.
- [x] Retain path and timing observations from two authorised speed-test
      services. The [network design](BENCHMARK-METHODOLOGY.md#network)
      uses one download provider and both services may share infrastructure.
- [ ] Evaluate a second independent download service under explicit
      permission, rate limits and the total response budget.
- [ ] Packet loss for `network.transfer`. Needs ICMP or raw sockets, so it is
      blocked on the privileged helper below. Declared as not measured today
      rather than inferred from TCP behaviour.
- [ ] Upload throughput for `network.transfer`, subject to finding an endpoint
      whose published purpose covers receiving bulk data.
- [ ] Compare matched IPv4 and IPv6 routes on controlled hosts. Current
      runs record observed families and responders. A paired experiment
      needs its own traffic allowance.
- [ ] Network in the endurance profile, to catch bandwidth quotas and traffic
      shaping over an hour — a real phenomenon the profile currently cannot see.
      Blocked on an endpoint whose operator has agreed to an hour of traffic;
      the existing allow-list is bounded by a per-run ceiling that cycling would
      breach. This is a conversation, not a code change.
- [x] Distinguish whole-machine residual CPU from attributed process time
      in the runtime load ceiling. Count valid observations and reset on
      intervals overlapping container work. Preserve temperature and time
      checks throughout. See [methodology](BENCHMARK-METHODOLOGY.md).
- [ ] Validate residual CPU under buffered fixture setup, kernel
      writeback and interpreter churn on small machines. The agent tracks
      [live supervised interpreters](experiments/2026-12-15-interpreter-cpu.md).
      Compare process and cgroup accounting with known membership and
      preserve gaps during handover before changing the guard.
- [x] Detect namespaced `/proc` directly. A process outside the initial PID
      namespace is in container scope, with or without a marker or a quota,
      and the load guard does not read host totals as its own.
- [ ] The load ceiling's thresholds are a share of the whole machine, so 10%
      means 6.4 cores on a 64-core host and 0.2 on a 2-vCPU VPS - a ~30x spread
      in operational meaning across the fleet this tool targets. A share is the
      right *shape* (contention matters relative to capacity) but the small end
      deserves checking against a real `unattended-upgrades` run before 1.0.
- [x] ~~**`Scope::BareMetal` is decided without recording why.**~~ Every branch
      of `detect_scope` cited its evidence except the bare-metal fallback,
      whose condition was `!vendor.is_empty() || !product.is_empty()` - true on
      any host that can open `/sys/class/dmi/id`, which includes every VM.
      `platform::tests::scope_detection_is_evidence_backed` failed on the
      machine it was found on, which reports the SMBIOS placeholder
      `Default string` for both fields. `dmi_identity` now treats the known
      placeholders as absent: a host with a programmed DMI is `BareMetal` and
      says so with the vendor named, and one without is `Unknown`, which is
      what the evidence supports. This changes what a bundle *claims*, not what
      a run *enforces* - `Scope::Unknown` arms the runtime load ceiling exactly
      as `BareMetal` does, since only `Container` disarms it.
- [x] ~~A failed `/proc/stat` read yields a zeroed telemetry snapshot, which both
      publishes a fabricated `cpu_busy_pct: 0.0` and resets the load-ceiling
      tallies.~~ The snapshot now carries `cpu_unavailable`, and three layers
      act on it. The sampler declares the failure instead of leaving `Default`
      zeroes that read as measurements. The load ceiling holds its tallies on
      such a tick rather than clearing them - the fail-open half, and the one
      that mattered: a host dropping every other sample could sit above the
      ceiling indefinitely without ever reaching the consecutive count that
      fires. And `TelemetrySummary` aggregates the four CPU figures over the
      ticks that were actually read, so an unmeasured tick no longer dilutes the
      mean that a degraded verdict rests on. Both maxima fold from `0.0` rather
      than `-inf`, because a run where no tick was readable would otherwise
      produce a bundle DCJ/1 refuses to canonicalise and therefore cannot sign.
      **Still open:** the four fields are still `f64` rather than `Option<f64>`,
      which is this module's own idiom for "not observable" (`cpu_freq_mhz`).
      The flag makes the absence detectable; `Option` would make it
      unrepresentable.
- [x] ~~`RunIndex::list` drops rows it cannot convert while `get` propagates the
      error, and `prune` selects by position in that list.~~ The two callers want
      different things, so they now get different functions. `list` still
      degrades to the rows it can read - one bad row must not blank a history
      someone is looking at - while `list_rows` also returns how many were
      unreadable, and `prune` **refuses outright** when any were. The window is
      positional, so an invisible row shifts it and `--keep-last 2` would keep
      one; deleting a benchmark result has no undo, and the index rebuilds from
      the bundles on the next start.
- [ ] Hard limits for the entire process group of interpreter workloads.
      [RSS supervision](adr/0013-executing-a-discovered-runtime.md) now
      stops the group on observed excess in the direct PHP or Node child.
      Short spikes and descendants remain a risk. Evaluate delegated
      cgroups with cleanup and compatibility tests on restricted hosts.
- [x] ~~The Web category's basket differs depending on whether PHP is installed:
      `php.runtime` roughly doubles the metric weight in it, and contributes
      nothing on a machine without PHP.~~ `CategoryOutcome` now publishes
      `modules`, the sorted module ids that contributed at least one *scored*
      metric to that category - taken at the point a metric is bucketed, so a
      module whose every metric went unreferenced is correctly absent.
      `metric_count` could not carry this: it cannot distinguish "one fewer
      module" from "the same modules measured fewer times". Recomputation
      compares the field, so a bundle claiming a basket its metrics do not back
      fails validation, and the HTML report prints it under each category.
      `darcbench compare` reports a differing basket as a named reason, over
      index schema 3. An *unrecorded* basket is skipped rather than reported,
      because a bundle written before the field is not evidence that the
      workloads differed.
- [x] ~~`runtime_exec`'s ancestor walk covers the *resolved* path only, so an
      attacker who controls an ancestor of an allow-listed *name* can retarget a
      directory symlink.~~ `check_unresolved_chain` walks the path as written
      with `symlink_metadata`, which is the pass that can see the links rather
      than what they point at. A symlink in the chain is checked by ownership
      alone, because permission bits on a symlink are meaningless on Linux and
      whoever owns the link chooses where it points. Still not an escalation -
      the target had to pass every other check either way - but "you may choose
      which trusted binary we execute" is not a property to leave in a program
      whose argument is that it does not execute what it has not verified.
- [x] Bind telemetry to signed cycle windows. Retention diagnostics
      check cycle positions and preserve missing observations. Review
      irregular intervals and incomplete cycles in physical trials.
- [ ] Record versions and configurations for future external adapters.
      Runtime and service contracts already include interpreter and
      database versions where applicable. Retain separate fio evidence
      for controlled comparisons.
- [ ] Optional fio adapter for `storage.mixed`, as a cross-check against the
      native implementation and as a route to io_uring queue depths. See the
      Phase 2 note in [ROADMAP.md](ROADMAP.md) for why native came first.
- [x] **Keep evidence when pgbench stops.** Completed phase summaries survive
      as unscored observations. Reports can identify the stage, exit status
      and an explicit out-of-space diagnostic without copying server output.
      See the [isolated interruption test](experiments/2026-12-30-pgbench-interruption.md).
- [ ] **Measure natural WAL pressure on a fast host.** Data and WAL share a
      512 MiB tmpfs. Record free space, WAL growth and checkpoint timing
      during an unmodified run under the existing memory limit. Injected
      pressure cannot establish a throughput threshold. A larger tmpfs
      affects the declared budget and a different checkpoint policy would
      require a new workload version. Keep both fixed pending measurements.
- [x] **Avoid extrapolating from a tiny final storage probe.** Version
      4.0.0 reserves three equal probes per step. Stop before the remaining
      phase allowance would prevent doubling the previous probe size.
      [Replay the recorded decisions](experiments/2026-12-30-storage-calibration.md).
- [ ] Characterize the frequency and wall-time cost of the QD1 floor on
      rotational, flash and remote storage. Include short projections and
      incomplete runs. Keep the first attempts in the analysis.
- [ ] `storage.mixed` reaches queue depth with one thread per outstanding
      operation. `io_uring` would be cheaper and would let depths above ~32 be
      measured without the scheduler dominating, but needs either `unsafe` or a
      vetted wrapper crate.

## Agent

- [x] ~~SQLite run index replacing the directory scan; retention and pruning.~~
      Bundles remain the source of truth; the index is rebuilt from them at
      startup by `reconcile`. The [saved view](API.md) pages by exact finish
      time and run ID. Fleet-scale queries remain open for Phase 7.
- [x] ~~**A fresh `serve` lists runs it cannot open.**~~ `get_run`, `get_bundle`,
      `get_report` and `stream_events` resolved only through `RunManager::get`,
      which searches the in-memory `runs` vector - populated solely by runs
      *this* process started. So a `serve` started after a CLI run listed the
      run and answered 404 for its bundle, its report and its event stream,
      while the files sat in the run directory the whole time. The same defect
      the index was introduced to fix for the *list* (ROADMAP Phase 2), left
      half-migrated. Each now falls back to disk on an in-memory miss, per the
      ADR-0005 hierarchy: bundles are the truth, the index caches them, memory
      caches that. The event stream replays `events.ndjson` and closes - there
      is no live stream to join once the process that ran it has exited - and
      it parses strictly, so an undecodable record is reported as
      `event_log_unreadable` rather than silently shortening the replay.
      `cancel` answers `run_finished`, whichever process ran it.
- [x] [Control a CLI run](OPERATIONS.md#control-from-a-second-terminal)
      with `status --live` and `cancel RUN_ID` over an opt-in Linux Unix
      socket. Dashboard runs keep their authenticated HTTP controls.
- [x] Interrupted runs are named by `status` and at `serve` startup, with
      the stage reached and the paths left behind. A run in progress in
      another process is never mistaken for one.
- [x] ~~Watchdog: max runtime, load ceiling, thermal guard, transfer ceiling.~~
- [x] Preview the selected plan and resource estimates with `doctor`.
      Runtime checks still apply when the actual workload starts.
- [ ] Privileged helper separated from the unprivileged HTTP process, for the
      Phase 2+ modules that need capabilities.
- [x] [Shell completion](OPERATIONS.md#shell-completion) generated from the
      command parser and compiled module registry.
- [ ] Plan a compatibility window for removing legacy query credentials
      from the [read API](API.md). The current dashboard uses a fragment
      for generated tokens, sends a bearer header to open a session and
      uses a read-only cookie for EventSource. Legacy query credentials
      can still reach proxy access logs.
- [x] Reuse the encoded values of ordinary events for the canonical
      digest. The log preserves transport order and the old encoder
      handles oversized or unusual objects. The independent reader
      checks every event, including fields it does not recognise.
- [ ] Evaluate streaming `EventRecord::ndjson` to private storage during a
      run. Preflight budgets for the retained record and the manager bounds
      resident completed runs. A streaming design must preserve order,
      cancellation and the signed prefix under persistence failures.

## Protocol and clients

- [ ] Generate TypeScript types from the Rust protocol once it stabilises;
      today a CI parity check covers the gap.
- [x] `scripts/check-protocol-parity.sh` compares each Rust wire tag
      with its `Event::kind` mapping and the dashboard event list in CI.
      Regression tests cover incomplete declarations, duplicates and drift.
- [ ] Fuzz the event and bundle decoders (`cargo-fuzz`).
- [ ] Compression for the SSE stream on slow links.

## UI

- [x] ~~Radar / balance visualisation~~ — hand-rolled SVG, no dependency, with
      the ranked category list beside it as the text equivalent. `balance_index`
      is derived client-side from the category scores because the score event
      does not carry it; publishing it on the event would remove the
      duplication.
- [x] ~~Run-to-run comparison view~~ — over `darcbench compare` and
      `GET /api/v1/runs/{a}/compare/{b}`. The local picker can compare
      across pages. [Server-to-server review](READING-A-REPORT.md#compare-copied-recordings)
      works from the terminal with two verified recordings. Import into
      the dashboard remains open.
- [x] [Inspect individual repetitions](DATA-MODEL.md#individual-repetitions)
      by cycle in a saved recording or from the terminal. Recheck each
      series against the signed recording on demand.
- [x] [Print a checked score sheet](READING-A-REPORT.md#print-a-score-sheet)
      from the local dashboard or the terminal without a history service.
- [ ] Settings: telemetry rate, theme, redaction preference.
- [x] [Playwright in CI](TEST-STRATEGY.md#running) checks the embedded
      recording view, session boundary and selected series on the GNU
      end-to-end job at mobile and desktop widths.

## Testing

- [x] Exercise [limited free space and inodes](experiments/2026-12-30-publication.md)
      in a disposable guest, including exhaustion after measurement starts.
- [x] Exercise [offline network and missing runtime prerequisites](experiments/2026-12-30-network-readiness.md)
      with both ordinary and strict admission, as root and an ordinary user.
- [x] Exercise bound and listening ports in [the packaged CLI tests](../scripts/e2e.sh).
      Check both the incumbent and the absence of new agent state.
      The [service failure trials](experiments/2026-12-30-container-diagnostics.md)
      cover failed cache and database startup, invalid WordPress
      provisioning, cleanup and retention of partial evidence.
- [x] ~~`scripts/e2e.sh` never fetches a per-run endpoint for a run it did not
      start inside the serving process~~ - which is why the `serve` defect above
      survived 45 green checks. It now asserts that `serve` returns the summary,
      bundle and report of a run made by an earlier process, that the replayed
      event stream matches `events.ndjson` line for line and ends on
      `run.completed`, and that cancelling a finished run is still refused.
- [x] Extend root and ordinary-user coverage to
      [live interpreter admission and memory failures](experiments/2026-12-30-runtime-memory.md)
      during description, calibration, measurement and cold starts.
- [x] Add a native arm64 CI job for the Linux candidate archive.
- [x] Slow-SSE-client test with a consumer that stops reading.
- [x] Tampered bundles. Rather than stored fixtures, a test edits every
      kind of value in the published corpus and requires each edit to be
      rejected. The sorted corpus makes every 97th selection reproducible.
      `DARCBENCH_HOSTILE_STRIDE=1` selects all 146,517 candidates. In the
      six-file corpus, 144,931 change an input and 1,586 have no effect.
      Run with `-- --nocapture` to see both counts.
- [x] [Measure Rust unit coverage](TEST-STRATEGY.md#rust-unit-coverage)
      with the pinned toolchain. Keep full workload checks separate.
- [ ] Collect [repeated CPU and memory measurements](FIELD-STUDY.md)
      from at least five distinct physical machines, separating the
      diverse survey from the reference calibration.
- [x] Enforce the declared MSRV (Rust 1.89) as a blocking workspace check.
- [x] Run `cargo deny` with advisories, licences, bans and sources in CI.
- [x] Bind eligible two-member MD RAID1 arrays to their visible members.
- [ ] Extend target attribution only where kernel observations can
      distinguish the full stack. Include negative and changing-layout
      controls before supporting additional volume managers.

## Research

- [ ] Primary-source capture for the providers marked "not captured" in
      [MARKET-RESEARCH.md](MARKET-RESEARCH.md), notably Vultr (returned 403),
      Linode/Akamai, AWS, Azure, GCP, Scaleway, netcup, RackNerd, Leaseweb,
      Hivelocity, IONOS, Equinix Metal.
- [ ] Repeatable, dated scraping process for plan metadata.
- [ ] Decide whether the Phase 4 OLTP workload is TPC-C-derived at all; if so,
      apply the HammerDB naming discipline in full.
- [x] Review published academic work on benchmark reproducibility for the
      calibration procedure. The [design review](experiments/2027-01-02-reference-design.md)
      distinguishes repeated runs, hosts and providers. The screen reports
      sensitivity to provider grouping. Physical calibration remains open.

## Documentation

- [ ] OpenAPI document generated from the router rather than hand-written.
- [x] [How to read a report](READING-A-REPORT.md), for non-specialists.
- [ ] Provider/plan taxonomy specification.
- [ ] Public methodology page suitable for citation.

## Discovered during implementation

- [x] ~~Geometric mean alone does not prevent one catastrophic subsystem being
      hidden~~ — fixed with the weak-link cap; test added.
- [x] ~~`serde_json` without `float_roundtrip` breaks signature verification
      after a disk round-trip~~ — feature enabled workspace-wide; regression test
      added.
- [x] ~~Path normalisation dropped `..` but not percent-encoded traversal~~ —
      any segment containing `..` is now dropped.
- [x] ~~Server-side validation waved through bundles naming an unknown scoring
      model, making arbitrary scores `Validated`~~ — unrecognised model is now
      fatal; regression test added.
- [x] ~~Score recomputation compared only total, categories and stability, so
      clearing `missing_required_categories` dodged the `Partial` downgrade~~ —
      every field is now compared and eligibility comes from the recomputed
      card.
- [x] ~~The single-run guard checked and inserted under separate locks~~ — now a
      single atomic check-and-insert; concurrency test added.
- [x] ~~The SSE handler snapshotted the backlog before subscribing, so an event
      emitted in between was lost~~ — order corrected; the code comment had
      claimed the correct order while the code did the opposite.
- [x] ~~The session cookie was marked `Secure` on non-loopback binds even though
      the agent serves plain HTTP, breaking SSE with 401~~ — now derived from
      `X-Forwarded-Proto`.
- [ ] `AccessToken::matches` compares in constant time only after a length
      check. The length is public (64 hex chars) so this is fine, but it should
      be revisited if variable-length tokens are ever introduced.
- [x] ~~The replay buffer is a `Vec` with `remove(0)` on overflow — O(n) per
      eviction~~ — now a `VecDeque` ring buffer; replay resumes by binary search
      rather than a scan.
- [x] ~~The sequence number was allocated outside the replay-buffer lock, so the
      module thread and the telemetry task could interleave and emit a lower
      `seq` after a higher one~~ — allocation, append and broadcast now happen
      under one lock; concurrency test added.
- [x] ~~A run was marked terminal before `events.ndjson` was written, so a
      consumer that waited for completion could read a run directory with no
      event log~~ — the terminal state is now published last.
- [x] ~~The 1 Hz telemetry sampler re-walked `/sys/class/thermal` every tick and,
      on hosts without `cpufreq`, re-read all of `/proc/cpuinfo` — whose cost
      the kernel scales with core count~~ — both sources resolved once; per-tick
      cost down ~40%.
- [x] Bound the cache of published runs by count and by bundle size.
      [History](API.md) describes the disk fallback, exceptions for
      warnings and unavailable indexes and the separate lifetime of
      active runs and unpublished failures.
- [x] Avoid formatting an owned reference key for each shipped metric.
      Long custom keys remain supported. The [score comparison](experiments/2026-12-30-sustained-scoring.md)
      also covers complete-cycle selection and retention windows.
- [ ] `memory.bandwidth` builds its permutation with two full-size arrays (the
      visit order, then the next-pointers). Peak construction memory is twice
      the chase working set, which the 3-buffer budget already covers, but a
      single-array construction would free real headroom on a small instance.
      Sharpened on review: the second array is not just an extra allocation, it
      is an extra *step*. Sattolo's algorithm run over an identity array already
      yields a single full-length cycle read as a next-pointer function, which
      is exactly what the chase wants — so `permutation()` could return `order`
      directly and drop both the `next` array and the O(n) pass that fills it.
      The rewrite changes which permutation a given seed produces, so it needs
      the pointer-chase latency to be re-measured on a known host before it
      lands, not merely a green test suite.
- [ ] The unit suite cannot run a full profile at a realistic working-set size:
      an unoptimised `memory.bandwidth` run took over eight minutes. Full-profile
      coverage lives in `scripts/e2e.sh` against a release build. A test hook for
      injecting `ModuleParams` would let the unit suite cover it cheaply.
- [x] ~~Preflight risk *fell* as a run got more invasive: the safety-class map
      dipped, sending `WritesTemporaryFiles` below `ComputeIntensive`~~ — the
      mapping is monotonic and a test pins that it stays so.
- [x] ~~`statvfs` on a state directory that does not exist yet reported unknown
      free space, which every guard treats as unsafe — so the first run on a
      fresh install would have been refused once any module wrote to disk~~ —
      free space now resolves against the nearest existing ancestor.
- [x] ~~`Profile::ReadOnly` reported itself standard, so a run that cannot
      measure writes could claim a comparable total~~ — now `Custom`, and the
      profile resolves to no module that writes.
