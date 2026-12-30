# Test strategy

Every measurement or scoring change needs a regression that would fail
without it. The candidate rehearsal on 15 December 2026 ran 1,301 Rust
tests per build profile, 111 dashboard tests and 99 Linux end-to-end
checks on x86-64. The separately gated PostgreSQL test uses a temporary
cluster. Check CI on the exact revision for current counts and results.

## Layers

| Layer | Where | What it proves |
|---|---|---|
| Unit | Alongside the code | Statistics, scoring arithmetic, parsers, path validation, auth |
| Property-ish | `stats`, `scoring` | Monotonicity, boundedness, determinism |
| Integration | `runner`, `server` | Full run lifecycle, event ordering, cancellation, persistence |
| Contract | `protocol`, `canonical` | Serialisation stability, forward compatibility, signature round-trip |
| End-to-end | `scripts/e2e.sh` | The real binary: doctor → run → verify → tamper detection |
| Reference | `scripts/check-links.sh` | Every path named in a document or a doc comment still exists |
| Dashboard | `apps/web/src/*.test.ts(x)` — Vitest, jsdom | The event fold, the API client, and what each panel says |
| Browser | Playwright in GNU CI and manual live checks | Saved results, session isolation and keyboard inspection in CI. Live streaming and run controls during a manual check. |

## What is covered today

### Scoring correctness — the highest-value tests
- A machine matching DARC-REF-1 scores exactly 1000.
- Doubling performance doubles the score.
- Latency inverted exactly once; a zero-latency reading is rejected.
- **One catastrophic category cannot be hidden** — asserts the pre-cap aggregate
  would have exceeded reference, then asserts the cap engaged. This test found a
  real methodology gap during development.
- A 2× spread between categories does *not* trigger the cap.
- Instability lowers the total, bounded at 10%.
- Failed modules contribute nothing; partial and custom runs are never standard.
- Scoring is a pure function — identical inputs give identical outputs.
- Category weights and every composite weight set sum to 1.0.
- The shipped model is flagged uncalibrated (fails the build if cleared).

### Measurement integrity
- SplitMix64 pinned to a reference vector, so a change to the generator — and
  therefore every corpus — fails loudly.
- Corpora identical across constructions.
- Every workload takes measurable time (would catch dead-code elimination).
- Runtime scales with iteration count (would catch loop hoisting).
- The compression corpus actually compresses (15–75%), so it is not a memcpy
  benchmark.
- Calibration lands in the right order of magnitude.
- Telemetry sampling stays under 25 ms per sample.

### Safety and security
- Path traversal rejected in run ids, module ids, state paths and asset routes,
  including percent-encoded forms.
- Cookie and query auth cannot start or cancel a run (CSRF).
- Malformed `Authorization` schemes rejected.
- Unauthenticated requests get 401, cookie-mutation gets 403.
- Reserved and privileged ports refused.
- Force overrides warnings but never blocking findings.
- Production-looking machines classified `ProductionRisk`.
- Agent key persisted at mode 0600; truncated key rejected; never in `Debug`.

### Result integrity
- The protocol parity check compares each explicit Serde tag with the
  matching `Event::kind` arm and the TypeScript event catalogue. It rejects
  unrecognised declaration layouts and duplicate names. Run
  `python3 -I scripts/test-protocol-parity.py` for the negative cases.
- Sign/verify round-trip; tampering with any covered field breaks it.
- **A bundle written to disk and read back still verifies** — the regression
  test for the float-canonicalisation bug found during development.
- Server-side validation detects an edited score via recomputation.
- Canonical JSON: sorted keys, no whitespace, insertion-order independence.

### Privacy
- Redaction is the default; revealing is opt-in and scope-restored.
- Hostname and MAC are `[redacted]` in serialised output.
- The performance digest ignores volatile and identifying values but moves on a
  real hardware change.

### Lifecycle
- The Quick release gate requires a signed bundle with all 33 metrics
  across CPU (10), memory (13) and storage (10). Both QD1 p99 series
  require at least 100 operations per repetition and five positive ranks.
  A [short series](experiments/2026-12-15-storage-evidence.md#quick-release-coverage)
  fails that gate. Check the ranks, warnings, evidence counters, score
  card and event stream independently even in that case.
- [Replay all eight storage calibration decisions](../scripts/check-storage.py)
  with rational arithmetic and check the actual write payload from the
  seeded mixed-access sequence. The [adverse conditions](experiments/2026-12-30-storage-calibration.md)
  include a single stalled probe, sustained slow I/O and insufficient
  budget for another full group.
- Both native Linux jobs exercise the packaged field helper from a private
  subdirectory with the documented sibling output path. Inspection and
  preflight must succeed. A recognised VM must then be excluded from the
  physical study. Preview must leave the agent state directory absent.
  Both jobs require the packaged offline verifier to reject this preview
  without producing results. The field tests also exercise a five-attempt
  fixture with a stub for the Rust verifier, including a reordered report,
  a changed observation with an internally consistent new summary, clock
  and identity changes, missing files and observer failures.
- Required Quick and Endurance integration runs propagate a nonzero exit
  without a retry. Before temporary state is removed, the harness tries
  to report the run state, last module, its status and a stop category.
  Only predefined labels are printed from the bundle. Missing or truncated
  output cannot identify the cause. A cancellation alone cannot distinguish
  resource pressure from a signal.
- On a memory workload refusal, `live=zero` means that the live reading
  was unavailable or exhausted. For a positive reading, the harness can
  compare the initial effective capacity with the minimum required by the
  attempted allocation and with live capacity. The `initial_slack` and
  `lost` fields give upper bounds as fractions of initial capacity.
  For example, `le-1-32` means at most 1/32. Neither measurement identifies
  which process consumed memory. Exact byte counts stay in private evidence.
- The event stream is gapless, correctly ordered and terminates.
- Only one run at a time; a second is refused with 409.
- Cancellation produces a terminal `Invalid` bundle without corrupting the
  stream.
- Artifacts written and re-verifiable from disk.
- SSE replay returns exactly the events after a given sequence number.
- Three concurrent SSE readers follow the same run through cancellation.
  One starts at the beginning, one supplies `Last-Event-ID` and one
  supplies `last_event_id`. The test observes telemetry before it cancels,
  checks transfer completion and compares every expected ID, event kind
  and payload byte against the log, including the terminal frame.
- In both consoles, replay a continuous result, a gap before or after
  the final score and a terminal verdict with only a provisional score.
  Check the total and category values as well as the calibration label.
- For every known live event, check the displayed fields and accept
  additive fields. Replay a damaged terminal frame and a pair of empty
  successful connections. Confirm normal resume preserves the ID and
  that only one new subscription can start over without a cursor.

### Reports
- Cancel after one module finishes. The stored JSON keeps the original
  score card for audit. History, terminal and HTML must suppress unusable
  scores, including when an older index still holds a number.
  Exercise recorded invalidation and a failed local recheck separately.
- HTML escaping neutralises injection from hostile inventory strings.
- Reports are self-contained — no `http://`, `https://` or `<script` anywhere.
- The uncalibrated banner is present.
- The fallback console has no inline script that CSP would block.
- The browser job checks the authenticated HTML report at two screen
  widths. On a narrow screen it scrolls to the last measurement column
  with the first column still visible. It expands the disclosure sections
  and checks table widths under print styles as well.
- For a print rehearsal, export A4 and US Letter PDFs with default scale
  and backgrounds disabled. Compare the frequency of each numeric entry
  in table bodies with the extracted PDF text. Inspect column headings,
  row breaks, glyph contrast on white, margins and missing pages. Include
  historical models and completed, degraded and interrupted attempts.

### Dashboard
Run in CI by the `Web UI` job with `pnpm test`, against the same Vite
configuration the embedded bundle is built with, and type-checked by
`tsc --noEmit` alongside the application code.
- **The event fold is idempotent.** A tail re-delivered after a reconnect
  changes nothing, so `Last-Event-ID` recovery cannot double-count.
- Warm-up samples are never charted; telemetry and the log stay bounded.
- Events are pooled and applied once per flush window, at once on a terminal
  event or a full pool — the observer-overhead rule, tested rather than assumed.
- The bearer token goes on every request, run ids are path-encoded, agent error
  codes survive to the UI, and the token leaves the URL only once the session
  exists.
- A comparison lists the largest regression first, never calls float noise a
  change, names what it could not line up, and discards the answer for a pair
  that is no longer selected.
- Category balance leaves facets out and recognises a total sitting on the
  weak-link cap.

Each of these was checked by breaking the code it guards and watching a test
fail.

## Gaps, stated plainly

| Gap | Plan |
|---|---|
| Protocol fuzzing | Extend targeted malformed-input tests with sustained fuzzing |
| Browser interaction | Extend the Chrome checks to other engines and assistive technology |
| Native arm64 CI tests the static archive | Extend coverage to physical topology, thermals and sustained load |
| Host privilege differences | Expand root and non-root integration coverage |
| Filesystem admission | Repeat disposable low-capacity and staging tests across more storage stacks |
| Crash recovery | Exercise power loss at additional persistence boundaries |
| Six historical runs on three hosts | Collect repeated physical series on current builds using the [field protocol](FIELD-STUDY.md) |
| Event streaming under pressure | Measure slow clients over longer disconnections |
| Unit coverage includes test code | Measure release workflows separately before setting a coverage threshold |

See the [isolated proxy rehearsal](experiments/2026-12-30-proxy.md)
for the separate Nginx and Apache configuration checks. The
[publication rehearsal](experiments/2026-12-30-publication.md) covers
mounts with limited bytes or inodes and loss of space during a workload.

## Rust unit coverage

Use a Linux development environment with the pinned toolchain and the
locked dependencies cached. The optional measurement uses Rust's LLVM
component directly. Profiles, test binaries and the compiler wrapper
live in a fresh temporary directory for this invocation. Allow space
for a second test build. Local state tests require a trusted temporary
directory. Leave the state checks in place.

```bash
rustup component add llvm-tools-preview
python3 -IB scripts/unit-coverage.py --html target/unit-review
```

Choose a new output directory on each run. If the LLVM component was
extracted separately, set `DARCBENCH_LLVM_TOOLS` to its bin directory.
Both tools must match the LLVM version of the active Rust compiler.
Cargo runs offline. A failed build, test or export stops the measurement.

`summary.json` reports covered and mapped lines per file and package.
The workspace percentage uses the combined counts. Review uncovered
regions in `html/index.html` locally. The listings contain source code
and may include absolute paths. Omit `--html` for counts alone.

The measurement includes test functions in workspace library and binary
sources, including the control plane. It excludes dependencies, build
scripts, doctests and separate integration targets. Ignored tests and
tests matching `full_run` do not run. Use the release suite and the
isolated end-to-end jobs for evidence about actual workloads.

## Deterministic fixtures

Every corpus is generated from `CORPUS_SEED` via SplitMix64. Reference vectors
pin the generator. Where tests need timestamps or randomness they construct them
explicitly rather than reading the clock, so tests do not fail at midnight.

## Running

The [Linux test job](https://github.com/davabe/darcbench/actions/runs/49655935135/job/152941197601)
recorded five lifecycle failures without a module attempt. Its log cannot
establish whether preflight or private scratch preparation prevented work.
Test builds now report the risk class and check codes or the scratch error
kind on those paths. They omit messages and inventory values. A
[later CI run](https://github.com/davabe/darcbench/actions/runs/52689313385/job/163061989410)
confirmed a production warning before those five tests reached a module.
The diagnostic did not distinguish a panel from a listener.

Tests that can start a live agent workload are now in
[`runner::tests::live`](../crates/darcbench-agent/src/runner/tests/live.rs).
Run them serially on an isolated Linux machine. CI requires the group
separately in the Rust job and checks the count to catch an empty filter.
The normal preflight still applies. A refusal fails the job. A production
warning distinguishes a hosting panel and a service listener. The two
`production_indicators` flags in `doctor --json` come from the same inventory
as the preflight. CI can report either or both without logging ports,
panel names or raw findings. A gap in listener coverage has its own
finding even if neither flag is set. Only the live group and the end-to-end script
start full agent workloads. The other crates still run kernel and
memory smoke tests, so use a development host for the full workspace.

The Rust job, GNU end-to-end job and native archive tests use the Ubuntu
24.04 image family. A [GNU job on the rolling image](https://github.com/davabe/darcbench/actions/runs/52709861848/job/163129448775)
stopped before measurement when the agent detected a service listener.
The log cannot identify the service or establish why it was present.
The [Rust job on the pinned image](https://github.com/davabe/darcbench/actions/runs/52718556494/job/163158262875)
also saw a service listener. Keeping the runner family consistent
removes one variable but cannot guarantee an idle host.

Run these CI workloads only on [fresh GitHub-hosted virtual machines](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).
The [integration harness](../scripts/ci-loopback.sh) asks systemd for a
temporary [private network](https://manpages.ubuntu.com/manpages/noble/en/man5/systemd.exec.5.html)
with only loopback available. Only the namespace setup uses elevated
privileges. Project scripts, agent and tests must run with the original
nonzero UID and GID, no capability budget and no new privileges.
Before any live test it verifies the new namespace, requires a clean
preview, listens on a local cache port and checks that the agent now
refuses the run. A fresh preview must pass after the socket closes.
The job fails if isolation or any of these checks fails.

The GNU end-to-end job runs the [Chrome check](../apps/web/scripts/check-recording.mjs)
after collecting Quick and Endurance results and before pruning either run.
It uses the embedded production UI, checks rejection without a session and
opens both recordings with a read-only session at 320 and 1366 pixels. It
checks the event count, selects the peak compute CV by keyboard, matches
the digest, cycle and repetitions and returns focus to the original button.
The page may only read its own assets, the review and the selected series.
The driver comes from the frozen web lockfile. The runner supplies Chrome.
Neither is shipped in an archive.

This arrangement exercises local transports without exposing the test
services to the runner network. It shares the VM's CPU, memory and disks.
It cannot establish whether another network namespace is hosting a
production service. Never use the CI harness on a shared system or to
qualify a machine for field measurements. Ordinary agent commands and
local tests continue to inventory the caller's actual network.

On Linux CI, compile the test executables first. Before starting the suite
or an end-to-end job, [check the one-minute load](../scripts/check-ci-load.py)
per CPU in the affinity mask. Allow up to 180 seconds to reach 0.70 or
less, sampling every five seconds. For live tests and end-to-end jobs,
also supply the built agent. A CPU-only `doctor` checks service listeners
within that same deadline. Only the preview may repeat while a listener
is present. A persistent listener, incomplete coverage, invalid preview
or other refusal fails the job. Checks report categories only. The
agent still performs its full preflight and runtime checks. Never retry
a failed measurement to select a better outcome.

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
python3 -I scripts/test-ci-load.py
python3 -IB scripts/test-unit-coverage.py
python3 -I scripts/test-static-linker.py
cargo test --workspace --release --locked --no-run
python3 -I scripts/check-ci-load.py
RUST_TEST_THREADS=1 cargo test --workspace --release --locked
cargo build --release --locked -p darcbench-agent --bin darcbench
python3 -I scripts/check-ci-load.py --agent target/release/darcbench
cargo test --locked --release -p darcbench-agent --bin darcbench -- --ignored --test-threads=1 runner::tests::live::
(cd apps/web && pnpm install --frozen-lockfile && pnpm test && pnpm build)
python3 -I scripts/test-field-study.py
python3 -I scripts/test-json-timing.py
python3 -I scripts/test-release-notes.py
./scripts/check-links.sh
./scripts/e2e.sh
```

The optimized memory smoke test compares the same read loop on 64 KiB
and 128 MiB buffers. The previous constrained 10.67 MiB stream could
fit inside the test machine's last-level cache. The test still requires
a cache-to-stream ratio of at least 1 and checks that both metrics
reproduce the reported ratio. Its largest allocation is the 384 MiB
triad. Allow for other parallel tests or use `--test-threads=1` on a
constrained runner. Scheduling and cache topology can still affect the
comparison. A ratio alone cannot prove DRAM residency.

A previous optimised test failed once at 0.80×. The failure did not recur
in three ABBA blocks, six observations per fixture. Median cache-to-stream
ratios were 1.68× for the constrained setup and 4.02× for the larger stream.
The latter took about four times longer. The change reduces the chance
of comparing two cache-resident buffers. It does not establish that
scheduling-related failures are eliminated. Only the test fixture changed.

Use an optimised binary for comparisons. Debug calibration costs more
time and does not represent the release build.

## Acceptable variance per module

See [BENCHMARK-METHODOLOGY.md](BENCHMARK-METHODOLOGY.md) §8. Those figures are
targets to validate during Phase 2 calibration, not measured results.
