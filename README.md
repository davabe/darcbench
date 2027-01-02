<div align="center">

# DARC//BENCH

**Deployment · Application · Runtime · Compute**

A benchmark suite for real servers — dedicated, VPS, cloud, bare metal, homelab
and web hosting — that measures what actually makes a server good at hosting
things, and refuses to publish a number it cannot defend.

*Tombatossals Softworks LLC*

</div>

---

## Status

**0.3.0-rc.3 is a Linux release candidate for field testing.**
The measurement engine and offline reports are available for evaluation.
Physical reference calibration and public ranking remain open.

| | |
|---|---|
| ✅ Working | Agent, embedded dashboard, live event streaming, cancellation, eleven modules (`cpu.mixed`, `memory.bandwidth`, `storage.mixed`, `network.transfer`, `web.static`, `php.runtime`, `node.runtime`, `database.oltp`, `database.cache`, `wordpress.site`, `deployment.container`), every profile, scoring pipeline, signed result bundles, HTML/JSON/NDJSON reports, tamper detection, external load-generator mode, reverse-proxy integration |
| ⚠️ Not calibrated | The scoring model `dbs/0.3.0-dev` has **not** been calibrated against reference hardware. Raw measurements are real; scores are development output |
| Phase 5 in progress | [Private history](apps/control-plane/PRIVATE.md), agent enrolment, resumable uploads, independent rescoring and offline comparisons |
| ⏳ Not built yet | Public service, remote run initiation, server verification tiers, public results and leaderboards |

Scores remain `uncalibrated`. A standard total requires a complete Standard
or Deep plan with all referenced inputs. It does not establish independent
validation. The external Network category is diagnostic and has no weight
in Total. Missing direct application evidence withholds the corresponding
application score. See the [scoring rules](docs/SCORING-SYSTEM.md).

Default `quick` and `standard-local` avoid external measurement traffic.
Standard and Deep run [network.transfer](docs/BENCHMARK-METHODOLOGY.md#network).
MySygnal and Speeed can observe your source IP, request times and workload
version. The agent sends no results or inventory to them. Preflight names
both services and the 512 MiB HTTP response allowance. Metered traffic
can be higher. The agent paces downloads and stops on an HTTP refusal.

---

## Why this exists

The server benchmarking landscape is split between two things that do not meet.

On one side, excellent single-purpose tools — `fio`, `sysbench`, `wrk`,
`iperf3` — that measure one subsystem precisely and leave you to interpret the
numbers. On the other, shell scripts that run three of those tools and print
their output, which is genuinely useful for a quick sanity check and cannot tell
you whether a €40/month VPS will host your WooCommerce store.

Neither answers the question people actually have: **is this server good, for
what I am going to do with it, and can I trust the answer?**

DARCBench is built around four commitments:

1. **A defensible methodology.** Calibrated iteration counts, warm-up
   repetitions, medians over means, published variance, non-parametric
   confidence intervals, flagged-not-deleted outliers.
2. **Raw measurements are the product.** Scores are derived and recomputable.
   Every repetition is kept, in physical units. A new scoring model can rescore
   every historical run without re-running a single benchmark.
3. **Results you can check.** Bundles are Ed25519-signed over canonical JSON.
   The server never trusts a bundle's own verdict — it recomputes every score
   from the raw metrics. Edit a score and both checks fail.
4. **Use an isolated machine.** A run can consume available CPU, memory,
   storage bandwidth and network capacity. Inspect the plan with `doctor`
   and check for other tenants and services. Production detection is a
   heuristic. Even `read-only` applies load and writes result files.

---

## Quick start

The agent supports Linux x86-64 and arm64. The tested static packages
include the dashboard. See [how to verify a field build](docs/RELEASE-STRATEGY.md#field-builds)
and the [offline CPU and memory study](docs/FIELD-STUDY.md). That study
requires Python 3.11 or newer. It uses an explicit subset with Standard
sampling, returns a Custom result and never contacts a measurement service.
Use the packaged [study verifier](docs/FIELD-STUDY.md#verify-a-complete-study)
to check all five local recordings before interpreting the summary.

For a source build, install Rust through rustup. Node.js and pnpm are
optional if you only need the built-in console. Release builds use the
following toolchains.

| | Pinned in | Version |
|---|---|---|
| Rust | [`rust-toolchain.toml`](rust-toolchain.toml) | 1.97.1 |
| Node.js | [CI workflow](.github/workflows/ci.yml) | 24.20.0 |
| pnpm | `packageManager` in [`apps/web/package.json`](apps/web/package.json) | 11.20.0 — pnpm ≥ 10 self-selects it |

CI verifies the Rust and pnpm pins and separately checks the workspace
minimum of Rust 1.89. Run pnpm inside `apps/web` so that the dashboard
uses its own package manager version.

> **On dependency build scripts.** [`apps/web/pnpm-workspace.yaml`](apps/web/pnpm-workspace.yaml)
> declares `allowBuilds: { esbuild: false }`. esbuild's postinstall script is
> deliberately **not** run: esbuild 0.28 ships its native binary through
> platform-specific optional dependencies, so the build works without it, and
> not executing third-party install scripts is the more conservative
> supply-chain position. The declaration is not optional — with the decision left
> undeclared, pnpm 11 exits non-zero with `ERR_PNPM_IGNORED_BUILDS` and breaks
> `install && build`. Use `allowBuilds` here rather than
> `pnpm.ignoredBuiltDependencies` in `package.json`: the latter is read by
> pnpm 10 only and silently ignored by pnpm 11.

```bash
git clone https://github.com/davabe/darcbench && cd darcbench

# Optional: build the full dashboard (skip for a Rust-only build)
(cd apps/web && pnpm install --frozen-lockfile && pnpm build)

cargo build --locked --release  # binary at target/release/darcbench
```

> **Run pnpm from `apps/web`, not `pnpm --dir apps/web` from the root.** Both
> Corepack and pnpm's own version manager resolve `packageManager` from the
> *invocation* working directory; Corepack never sees `--dir` at all. From the
> repository root — which has no `package.json` — a Corepack-managed setup
> silently runs whatever pnpm it defaults to instead of the pinned one, which
> defeats the pin. The subshell keeps your own shell where it was.

### Check the machine before touching it

```bash
./target/release/darcbench doctor
```

```
  PLANNED RUN  (this is an estimate, nothing has run)
  profile          quick
  modules          cpu.mixed, memory.bandwidth, storage.mixed
  time             ~66 s
  disk space       1.2 GiB
  peak memory      1.2 GiB
  HTTP limit       0 bytes
  disk writes      5.9 GiB in total (flash endurance)
```

This is an excerpt. The full output also describes the machine, gives the
risk class, lists every finding and ends with a verdict. Exit code 0 means
ready and 2 means that preflight would refuse the run.

### Benchmark from the terminal

```bash
./target/release/darcbench run --profile quick
```

### Or open the dashboard

```bash
./target/release/darcbench serve
```

By default the agent prints a loopback URL with a secret fragment.
The bearer stays valid for the life of the process. For a remote
machine, forward the port over SSH.

```bash
ssh -N -L 7842:127.0.0.1:7842 user@your-server
```

Open the printed URL locally. The shell, static assets, health check
and capability metadata are public. The inventory, results and workload
controls require authentication. With a fixed bearer, add the private
`#token=` fragment yourself. See [dashboard access](docs/INSTALLER-AND-DISCOVERY.md#dashboard-access).

### Verify a result

```bash
./target/release/darcbench verify corpus/2026-08/run_50437d01997f7a2810a44842f0376235.json
```

```
  signature        valid
  score recompute  matches reported metrics
  evidence         31 sampled metrics, 2 summary only
  module attempts  0 contracts checked, 3 unknown, 0 incomplete, 0 unattempted
  ...
  verdict          Partial
    - RequiredModuleMissing { module: ModuleId("network.transfer") }
    - RequiredModuleMissing { module: ModuleId("web.static") }
```

Changing a score breaks both checks. A successful offline check can earn at
most `SelfReported`. A server can only award `Validated` to a calibrated
standard total.

To check a whole corpus and keep both the original and derived cards, use
the [batch worker](apps/control-plane/README.md).

```bash
cargo run --locked --release -p darcbench-rescore -- corpus/2026-08/*.json
cargo run --locked --release -p darcbench-rescore -- --html corpus/2026-08/*.json > history.html
```

---

## Commands

```
darcbench                     what this is, and what to run next
darcbench completions <shell> write a completion script for this build
darcbench doctor              readiness and risk assessment
darcbench inspect             full system inventory as JSON
darcbench serve               local dashboard (loopback by default)
darcbench run --profile ...   benchmark from the terminal
darcbench web-target          host an origin for a load generator on another machine
darcbench web-drive           drive load against a web-target, with its consent
darcbench proxy ...           preview / apply / roll back a reverse-proxy config
darcbench status              recent runs
darcbench status --live       progress of a CLI run started with --local-control
darcbench cancel <run_id>     ask that CLI run to stop and save what it measured
darcbench compare <a> <b>     two runs, metric by metric
darcbench report [run_id]     stored bundle, or --html / --diagnostics
darcbench report --summary    check the latest completed recording in a terminal
darcbench report --score      trace the inputs, stability adjustment and cap (add --json for detail)
darcbench report --sheet      write a checked, printable score summary to stdout as HTML
darcbench report --timeline   inspect telemetry across the whole recording (add --json for ranges)
darcbench report --timeline --external-above 4   locate readings above 4% residual CPU
darcbench report --samples MODULE/METRIC   inspect repetitions for one cycle
darcbench verify <bundle>     signature + score recomputation
darcbench connect identity    local public key for optional private enrolment
darcbench connect enrol       redeem an invitation over a Unix socket
darcbench connect upload      send one signed bundle to private history
darcbench prune               retention policy; reports unless --confirm
darcbench uninstall           reports what it would remove; --confirm to do it
```

Global: `--json`, `--no-color`, `--non-interactive`, `--home <dir>`,
`--log <level>`.

In Bash, `source <(darcbench completions bash)` enables tab completion
for the current session. See [shell completion](docs/OPERATIONS.md#shell-completion)
for Zsh, Fish, Elvish and PowerShell.

For long jobs over SSH, see [control from a second terminal](docs/OPERATIONS.md#control-from-a-second-terminal).
The [category breakdown](docs/READING-A-REPORT.md) in `report --summary`
shows the cycle and metric with the widest relative spread in each category.
Use [the score breakdown](docs/READING-A-REPORT.md#follow-a-score)
to see how much weight each measured ratio received and which inputs
are missing from a withheld application score.

To investigate a surprising result, try
`darcbench report --samples cpu.mixed/integer_sort.multi --cycle 0`.
The [repetition view](docs/DATA-MODEL.md#individual-repetitions) shows
which observations counted and how sensitive the median is to any one
of them. Select a metric name in a saved dashboard recording for the same view.

For unattended checks on a dedicated machine with no TCP listeners, use
`darcbench doctor --require-all --profile quick` followed by
`darcbench run --require-all --profile quick`. Default completion can
include failed modules. See [strict checks](docs/OPERATIONS.md#strict-cli-checks)
for exit codes and prerequisites.

For an existing recording, `darcbench verify bundle.json --events events.ndjson --require-complete`
checks that every selected module finished without degradation. Exit 4
means verification succeeded and the recording failed the completion check.
This offline check cannot establish host isolation. For a deliberate
comparison across inventories use `darcbench compare --scope cross-host <a> <b>`.
For [two copied recordings](docs/READING-A-REPORT.md#compare-copied-recordings),
give each folder a `bundle.json` and its matching `events.ndjson` and run
`darcbench compare --recordings --scope cross-host ./a ./b`. It leaves
local history untouched.

To keep a series on one executable, pass `--expect-agent-sha256 "$AGENT_SHA256"`
to both `doctor` and `run`. Use the executable digest from your verified
package. A mismatch or unreadable image stops before planning, including
with `--force`. See [how to check a build](docs/READING-A-REPORT.md#5-is-server-a-better-than-server-b).

## Profiles

| Profile | Nominal duration | Purpose | Status |
|---|---|---|---|
| `quick` | 3–6 min | First look at a VPS · makes no outbound connection | ✅ |
| `standard-local` | Varies | Standard sampling on CPU, memory, storage and loopback web, classified Custom | ✅ |
| `standard` | 10–20 min | Includes external network diagnostics and loopback web | ✅ |
| `deep` | 30–60 min | Everything, including PHP, Node, databases, WordPress and containers | ✅ |
| `endurance` | 1 h | Observe sustained performance and telemetry | ✅ |
| `read-only` | 4–8 min | CPU and memory only | ✅ |
| `web` | 8–15 min | Static, TLS, PHP, Node | ✅ |

A profile with no implemented modules says so and refuses to start, rather than
running a subset and calling it that profile.

`read-only` resolves to compute and memory only, and is structurally `Custom`:
a run that cannot measure write throughput, write latency or fsync cost must not
be able to claim a comparable total.

`endurance` is the only profile that repeats. It runs its module set in cycles
for a target hour and reports how much of the opening performance survived.
Telemetry can suggest possible causes. Attribution needs independent
evidence. Durations vary with the machine, preparation and extra sampling.
The dashboard's **Raw measurements** table follows the two latest cycles
with results. Use **Older** and **Newer** or the slider to inspect earlier
cycles. **Latest** resumes automatic updates. Live samples stay visible
while you browse. The signed bundle retains the complete history.

To revisit a saved run, open **History and comparison**. With one finished
run select **Review recording**. With multiple runs choose **Review baseline**
or **Review candidate**. The new tab uses the current read-only session
to check the saved bundle and complete event log. It shows the original
verdict alongside the local recheck, measurements, cycle changes and
recent telemetry. Only the compact review goes to the tab. Keep the original
`events.ndjson` alongside `bundle.json`. Reviewing a long run reads both
files, so wait until other measurements finish on a busy host.

---

## Repository layout

```
crates/
  darcbench-protocol/   wire types: ids, metrics, statistics, events, run lifecycle
  darcbench-inventory/  read-only discovery, telemetry, privacy redaction
  darcbench-scoring/    the pure scoring model
  darcbench-core/       portable measurement engine: module contract, harness,
                        workloads, cpu.mixed, memory.bandwidth
  darcbench-modules/    server workloads, allow-list registry
  darcbench-characterise/ cross-OS characterisation instrument (no scores)
  darcbench-report/     bundles, canonical JSON, Ed25519 signing, validation, HTML
  darcbench-agent/      CLI, dashboard server, orchestration, preflight
apps/
  web/                  React + TypeScript dashboard, compiled into the binary
  control-plane/        Phase 5 private service and offline batch worker
benchmarks/             machine-readable module manifests
docs/                   methodology, architecture, threat model, ADRs
scripts/ tests/         validation and end-to-end checks
```

## Documentation

**Start here**
[Product Bible](docs/PRODUCT-BIBLE.md) ·
[Architecture](docs/ARCHITECTURE.md) ·
[Roadmap](docs/ROADMAP.md) ·
[Public results](docs/PUBLIC-RESULTS.md) ·
[Calibration runbook](docs/CALIBRATION-RUNBOOK.md)

**Reading results**
[How to read a report](docs/READING-A-REPORT.md)

**The methodology**
[Benchmark methodology](docs/BENCHMARK-METHODOLOGY.md) ·
[Scoring system](docs/SCORING-SYSTEM.md) ·
[Module spec](docs/BENCHMARK-MODULE-SPEC.md) ·
[Research sources](docs/RESEARCH-SOURCES.md)

**Building on it**
[Core extraction](docs/CORE-EXTRACTION.md) ·
[API](docs/API.md) ·
[Real-time protocol](docs/REALTIME-PROTOCOL.md) ·
[Data model](docs/DATA-MODEL.md)

**Operating it**
[Installer & discovery](docs/INSTALLER-AND-DISCOVERY.md) ·
[Operations](docs/OPERATIONS.md) ·
[Privacy](docs/PRIVACY.md) ·
[Threat model](docs/THREAT-MODEL.md)

**Decisions** — [ADR index](docs/adr/)

---

## What DARCBench will not do

Constraints, not backlog items:

- **Never benchmark an arbitrary URL.** A load generator pointed at a
  user-supplied target is a DDoS tool with a scoring model.
- **Never query a cloud metadata endpoint.** Those responses carry credentials.
- **Never modify web server, panel or firewall configuration.**
- **Never touch a production database.** Modules create and destroy their own.
- **Never test a raw block device.**
- **Never publish an unauthenticated dashboard.**
- **Never let a hand-picked module set claim a standard score.**

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). The bar for a change that affects
measurement or scoring is a test that would fail without it.

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test --workspace --release
(cd apps/web && pnpm test && pnpm build)
cargo build --locked --release -p darcbench-agent   # e2e runs this binary, with the dashboard just built
# Isolated Linux host only
cargo test --locked --release -p darcbench-agent --bin darcbench -- --ignored --test-threads=1 runner::tests::live::
./scripts/e2e.sh
```

## Security

Report vulnerabilities privately — see [SECURITY.md](SECURITY.md). Please do not
open public issues for security problems.

## Licence

Apache-2.0 for the agent, protocol, scoring model and modules; AGPL-3.0 for the
control plane. Rationale in [LICENSE-STRATEGY.md](LICENSE-STRATEGY.md).
