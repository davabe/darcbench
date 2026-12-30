# Benchmark module specification

This specification describes the eleven built-in Linux workloads in the local
`0.3.0-rc.3` agent. The [Rust interface](../crates/darcbench-core/src/module.rs)
is compiled into the agent. The [registry](../crates/darcbench-modules/src/registry.rs)
selects trusted implementations by ID. A JSON file describes a workload and
cannot install or replace code.

## Version boundaries

| Contract | RC identifier | What it governs |
|---|---|---|
| Agent | `0.3.0-rc.3` | Build, orchestration and local interfaces |
| Catalogue | `darcbench.module/1` | Published workload manifests |
| Workload | Three numeric components per module | The experiment behind each metric |
| Event stream | `darcbench.events/1` | Live run events |
| Signed evidence | `darcbench.bundle/1` | Stored run, modules, environment and scores |
| Workload conditions | `darcbench.comparability/1` | Canonical per-module fingerprint |
| Scoring | `dbs/0.3.0-dev` | Current provisional reference values, weights and aggregation |
| Validation | `dbv/0.5.0` | Evidence checks and verdict rules |

The Rust trait has no stable binary plug-in ABI. Changing a workload does
not automatically change the bundle schema or the scoring model. Preserve
the signed version of each contract when reading historical data. A reader
adding optional fields must preserve the canonical representation of bundles
that lack them. Exercise verification against existing signed examples before
changing defaults, omission rules or number formatting.

## The manifest

Each [published manifest](../benchmarks) has a `schema` and explanatory
material, including the metric list and the repetition schedule. The agent's
`ModuleManifest` carries the fields needed for selection, disclosure and
comparison. The catalogue check maps `repetitions.kind` in JSON to
`repetition_policy` in Rust.

| Fields | Meaning |
|---|---|
| `id`, `version` | Stable dotted ID and complete workload version, carried together as `ModuleRef` |
| `title`, `purpose` | Human-readable name and experimental question |
| `repetition_policy` | `profiled`, `adaptive_cpu_memory` or `fixed` |
| `safety_class`, `dependencies` | Maximum declared class and prerequisites to disclose before execution |
| `max_bytes_written` | Storage allowance in bytes, including planned engine storage and temporary staging |
| `max_network_bytes` | Declared external response allowance in bytes |
| `cleanup` | Resources owned by the module and how it releases them |
| `validation`, `limitations` | Evidence requirements and boundaries on interpretation |
| `comparability` | Dotted paths to signed facts that must agree between runs |
| `stability_cv_bound` | Module stability threshold, subject to the metric-specific rules in the [methodology](BENCHMARK-METHODOLOGY.md) |

`ModuleId` accepts 1–96 ASCII bytes. Each dot-separated segment matches
`[a-z][a-z0-9_]*` and has at most 32 bytes. Declare dependencies explicitly
and document limitations even when every dependency ships with the agent.

### Built-in catalogue

Each link opens the exact definition. Counts include conditional and derived
metrics. A missing dependency, insufficient samples or an error can reduce
coverage. Space includes planned container storage and staging. It excludes
agent state, logs and repeated writes to the same file. A declared stability bound only
applies where the module can estimate dispersion. Both database modules
report one phase result per metric, leaving repetition CV undefined.
PostgreSQL also retains the underlying scheduled transactions in context.

| Workload | Version | Policy | Safety class | Space | Metrics | Bound |
|---|---|---|---|---:|---:|---:|
| [`cpu.mixed`](../benchmarks/cpu/cpu.mixed.json) | 4.0.0 | Adaptive | `compute_intensive` | 0 | 10 | 0.15 |
| [`memory.bandwidth`](../benchmarks/memory/memory.bandwidth.json) | 4.0.0 | Adaptive | `compute_intensive` | 0 | 13 | 0.15 |
| [`storage.mixed`](../benchmarks/storage/storage.mixed.json) | 4.0.0 | Profiled | `writes_temporary_files` | 2 GiB | 10 | 0.20 |
| [`network.transfer`](../benchmarks/network/network.transfer.json) | 4.0.1 | Profiled | `uses_network` | 0 | 7 | 0.30 |
| [`web.static`](../benchmarks/web/web.static.json) | 2.2.0 | Profiled | `provisions_services` | 0 | 7 | 0.20 |
| [`php.runtime`](../benchmarks/web/php.runtime.json) | 2.0.2 | Profiled | `provisions_services` | 64 KiB | 7 | 0.20 |
| [`node.runtime`](../benchmarks/web/node.runtime.json) | 4.0.1 | Profiled | `provisions_services` | 1 MiB | 7 | 0.20 |
| [`database.oltp`](../benchmarks/database/database.oltp.json) | 2.1.0 | Fixed | `provisions_services` | 0 | 12 | 0.15 |
| [`database.cache`](../benchmarks/database/database.cache.json) | 2.2.0 | Fixed | `provisions_services` | 0 | 6 | 0.15 |
| [`wordpress.site`](../benchmarks/wordpress/wordpress.site.json) | 2.0.1 | Fixed | `provisions_services` | 350 MiB | 5 | 0.20 |
| [`deployment.container`](../benchmarks/deployment/deployment.container.json) | 3.1.0 | Fixed | `provisions_services` | 176 MiB | 7 | 0.20 |

Only `network.transfer` declares external traffic. Its 512 MiB limit covers
decrypted HTTP responses read by the module. Other traffic can affect a
provider's bill. The `storage.mixed` footprint is separate from its enforced
logical write limit. See [resource accounting](BENCHMARK-METHODOLOGY.md#resource-accounting)
for the limits per pass and across Endurance cycles.

## Safety classes

`SafetyClass` increases from `observational` through `compute_intensive`,
`writes_temporary_files` and `uses_network` to `provisions_services`. The last
class covers local servers, runtime subprocesses and disposable containers.
An agent can report several resource costs even though a module declares a
single class.

[Preflight](../crates/darcbench-agent/src/preflight.rs) takes the maximum
class and evaluates findings for the actual selection. All eleven workloads
have at least `HeavyLoad` as their base risk. Likely production use or a
one-minute load average above two per logical CPU raises the risk to
`ProductionRisk`. An override can acknowledge warnings. Blockers remain
binding. A successful preview neither reserves resources nor guarantees
dependency availability when a module starts.

## The trait

The following signatures omit default bodies.

```rust
pub trait BenchmarkModule: Send + Sync {
    fn manifest(&self) -> &ModuleManifest;
    fn repetition_plan(&self, profile: Profile) -> Option<RepetitionPlan>;
    fn estimated_duration_s(&self, params: &ModuleParams) -> u64;
    fn estimated_peak_memory_bytes(&self, params: &ModuleParams) -> u64;
    fn estimated_write_volume_bytes(&self, params: &ModuleParams) -> u64;
    fn workload_runs_outside_this_process(&self) -> bool;
    fn run(&self, params: &ModuleParams, reporter: &dyn ModuleReporter)
        -> Result<ModuleOutput, ModuleError>;
}
```

`ModuleParams` includes the warm-up and measurement counts, adaptive flag,
target duration, requested threads, machine facts and optional private scratch
directory. Zero requested threads selects the effective parallelism. The
agent invokes modules sequentially on blocking workers.

- `repetition_plan` exposes the effective `warmup`, `measured`,
  `max_measured` and `target_rep_ms`. CPU and memory can append one equal
  batch in Standard and Deep. Network omits the time target. Static web
  applies a 300 ms floor. Fixed plans return `None` and describe their
  own schedules in the manifest.
- Estimate duration conservatively. Preflight uses the largest memory peak
  across sequential modules and adds declared write volumes. The default
  memory estimate is zero. Write volume defaults to the declared storage
  allowance per pass. A zero estimate leaves real overhead
  possible. Node and storage enforce separate logical write budgets.
- `workload_runs_outside_this_process` defaults to false. Both database
  modules, WordPress and deployment return true. The watchdog cannot
  attribute CPU used by a separate daemon to the agent by measuring the
  agent process alone.

## Reporter and result

```rust
pub trait ModuleReporter: Send + Sync {
    fn sample(&self, metric_key: &str, unit: &str, rep: u32, warmup: bool,
              value: f64, duration_ms: f64, module_progress: f64);
    fn warn(&self, warning: Warning);
    fn request_stop(&self, reason: &str);
    fn is_cancelled(&self) -> bool;
}
```

Publish progress in the range 0–1. Where repetitions exist, report completed
attempts with their phase, duration in milliseconds and physical value. A live
event can carry the running ordinal across phases. For analysis use the
retained `MetricSample` entries. Current profiled evidence numbers warm-ups
and measurements separately from zero. Index samples by module ID, cycle,
metric key, phase and repetition. In particular, PHP and Node both produce
`startup.cold`.

Poll cancellation between repetitions and within long operations. Return
`ModuleError::Cancelled` on cancellation, `Precondition` for unavailable
prerequisites, `Workload` for execution failures and `NoSamples` when no
usable evidence remains. Where a module preserves failed attempts as zero,
exclude them from positive-rate summaries. Document any metric that may be
withheld. An interrupted attempt can retain live events and bounded public
context through `ModuleError::with_evidence`. The runner preserves the
cause and publishes an empty metric list for that attempt. Request a stop
if unresolved cleanup makes subsequent work unsafe.

`ModuleOutput` returns metrics, typed warnings and a context map. Preserve
warnings in the output as well as reporting live warnings. The runner assigns
module status. A degrading warning can leave useful metrics and exclude a run
from direct comparison. Keep raw stderr, credentials, private paths and
identifying host data out of these fields.

The same rules apply to errors, as the runner writes them to both
`module.failed` and the signed result. Report a fixed operation and a
checked exit code. Never attach service logs or an arbitrary first line.
Parse each successful external response against the requested fact.
Missing or ambiguous facts must remain unknown. For an example see
[container disclosures](../crates/darcbench-modules/src/container/disclosure.rs).

Workloads own their temporary resources on success, error and cancellation.
Use exclusive private paths, bounded subprocess lifetimes, vetted binaries
and fixed arguments. Never build a shell command from operator input. Report
cleanup failures. Forced termination and blocked kernel calls can delay or
prevent cleanup. See [runtime discovery](adr/0013-executing-a-discovered-runtime.md)
and [module isolation](adr/0006-module-isolation.md).

For `php.runtime` 2.0.2 and `node.runtime` 4.0.1, signed module context
includes `resident_watch`. Each field is an unsigned integer. The verifier
checks `interval_ms` (50) and `limit_bytes` (128 MiB for PHP, 256 MiB for
Node). The sum of `observations` and `unavailable` times the interval must
fit within the module duration. The counts describe the supervisor's
coverage. They never enter a metric or comparison key.

## Metric conventions

- Use a stable key such as `crypto_sha256.single` within a workload.
  The reference table indexes a metric by module ID and key together.
- Record the unit and direction. Examples include `MiB/s`, `Mbit/s`,
  `ops/s`, `ms`, `IOPS` and a dimensionless cache speedup. Preserve raw
  units. Scoring and retention each apply the declared direction in their
  own calculation.
- A repeated measurement reports the median of usable measured values.
  Preserve warm-ups and outliers where samples exist. `outliers` indexes
  the retained vector. For derived or summary-only metrics document the
  inputs, estimator and evidence that a reader can actually recover.
- Set `measures_dispersion` or `tail_quantile` for the corresponding
  statistic. A change to either can affect validation. A percentile
  estimated from a mean and standard deviation has a different evidence
  basis from a percentile selected from observed request times.
- A diagnostic can intentionally lack a scoring anchor. In the current
  model, network phase latencies, jitter and the six observed PostgreSQL
  percentiles are diagnostic. Check the source model when interpreting
  `unreferenced_metrics`.

## Compatibility

| Change | Workload version policy |
|---|---|
| Compatible implementation fix preserving the measured work and valid sample semantics | Patch |
| Additive metric or compatible extension of sampling with the original metric definitions intact | Minor |
| Different measured work, corpus, seed, sizing, timing boundary or incompatible estimator | Major |

These are producer obligations. A version comparison cannot detect an
undeclared semantic change. The [bundle implementation](../crates/darcbench-report/src/bundle.rs)
accepts three numeric workload components for fingerprinting. Keep the
agent's release suffix out of `ModuleRef.version`.

For each result with metrics the agent adds `module.version` to the declared
keys, sorts and deduplicates them, then resolves values as follows.

1. `module.version` resolves to the numeric **major**. The full version
   stays in the module reference. `module.id` resolves to the ID.
2. `agent.build_target`, `agent.build_profile` and `agent.version` come
   from bundle metadata.
3. Other paths traverse the module context first, then the redacted
   inventory. Nested paths such as `plan.single_bytes` select JSON values.

The agent hashes the canonical schema, module ID, major and facts. It stores
the record in the reserved `context["darcbench.comparability"]` entry before
signing. Unresolved keys or a collision with that entry prevent a complete
record. A historical reader must preserve missing evidence.

Matching major versions and facts are necessary for direct comparison.
The [local comparison](../crates/darcbench-agent/src/index.rs) also checks
the signed bundles, build, environment, plan, metric and category coverage,
and the score model. See the [comparison rules](BENCHMARK-METHODOLOGY.md#signed-workload-comparability-evidence).
A new metric can therefore preserve existing metric semantics and change
whether the *whole runs* compare.

### Example from `cpu.mixed`

Version 1.1.0 introduced the adaptive schedule and 1.1.2 recorded the
worker selection policy. Version 1.2.0 confirms calibration probes and retains the
five workload definitions and both thread shapes. Version 1.2.1 also
binds the runtime feature map to the fingerprint. Version 2.0.0 changes
the timed allocation of the JSON output in both shapes. Version 3.0.0
uses a typed document and borrows strings when decoding. Version 4.0.0
moves both JSON buffers onto each worker's stack. The compiled manifest
exposes the following subset of fields.

```json
{
  "id": "cpu.mixed",
  "version": "4.0.0",
  "repetition_policy": "adaptive_cpu_memory",
  "safety_class": "compute_intensive",
  "dependencies": [],
  "max_bytes_written": 0,
  "max_network_bytes": 0,
  "stability_cv_bound": 0.15,
  "comparability": ["module.version", "platform.architecture", "agent.build_target", "threads", "calibration_policy", "isa_dispatch"]
}
```

The signed `module.version` fact records the major version, 4. CPU instruction dispatch,
thread placement and background activity still require interpretation. See
the [CPU evidence study](experiments/2026-12-15-cpu-evidence.md).

## Adding a module

1. Implement the trait and document timing, resources, dependencies, failure
   modes and cleanup. Choose the safety class and comparison facts.
2. Register the implementation in `Registry::builtin()`. Review selection
   restrictions, profile membership, preflight and watchdog attribution.
3. Publish `benchmarks/<category>/<id>.json`. Keep its declared fields in
   sync with the live catalogue. [The manifest check](../scripts/check-manifests.sh)
   compares those fields against the running agent. Catalogue tests compare
   profiled repetition tables with effective plans.
4. Review reference anchors, units, directions, required categories and the
   [scoring model version](adr/0007-scoring-versioning.md). Explain deliberate
   omissions. Add independent evidence checks for derived claims.
5. Test deterministic inputs, accounting limits, missing dependencies, worker
   failures, cancellation, cleanup and historical verification. Keep full
   workload trials separate from bounded regression tests.

## Third-party modules

The local RC supports built-ins only. Earlier plans for extensions called
for signed manifests, integrity hashes, resource bounds, sandboxing and
Custom-only results. Those remain design constraints for future work.
