# Session continuity

## 2026-12-29 | CPU baseline reset

- The pending RC3 now uses `cpu.mixed@4.0.0`. A matching agent version
  alone cannot identify the JSON workload. Check the executable hash
  and `doctor --json` module versions before starting a fresh series.
- See the [JSON allocation experiment](experiments/2026-12-29-json-allocation.md).
  Preserve 1.x, 2.x and 3.x results and keep private traces out of the repository.

## 2026-12-28 | 0.3.0-rc.3 under review

- The [candidate](../CHANGELOG.md) is pending review. No publication,
  field qualification, independent reviewer or reference calibration is implied.
- Keep the five-host [field study](FIELD-STUDY.md) separate from
  [reference calibration](CALIBRATION-RUNBOOK.md). Collect new runs with
  one verified executable. Validate predictions on independent application
  workloads before using composites for purchasing decisions.
- Operators must stop the private API and workers, back up the database and
  object store together and [migrate](../apps/control-plane/PRIVATE.md)
  before switching binaries. Revalidate stored results after upgrades.
- The six signed historical originals require a separate publication review.
  Preserve their bytes. New machine evidence stays private by default.

## 2026-12-22 | 0.3.0-rc.2

A correction release. The [release notes](../CHANGELOG.md) list the audit
results. The decisions and restrictions recorded for rc.1 below still apply,
except where the notes say otherwise.

- Field series started with rc.1 stay separate. The temperature sources and
  the inventory digest can differ on the same host.
- The state checks, the inventory and the private service were tested on one
  x86-64 host. The AMD, Arm, multipath and container cases use recorded
  fixtures. Confirm them on real hosts before relying on them.
- Tests that apply load need an idle machine. Preflight refuses them on a
  host that serves traffic, so use the CI results of the exact revision.
  An orchestrator test can use `Registry::of` with recorded metrics instead.
- Two files of the public corpus contain a hardware address inside an
  interface name. They are signed originals and stay unmodified unless the
  project owner decides otherwise.

## 2026-12-15 | 0.3.0-rc.1

The candidate is a Linux field build for x86-64 and AArch64. The
[release notes](../CHANGELOG.md) list changed contracts. The
[roadmap](ROADMAP.md) separates implemented features from physical
qualification. No reference calibration or public ranking is claimed.

- Rust 1.97.1 is pinned. MSRV is 1.89. The release dashboard uses Node
  24.20.0 and the pnpm version in `apps/web/package.json`.
- The external target's concurrent response limit uses compare-and-exchange.
  Rust 1.100.1 deprecates `fetch_update`, while its replacement `try_update`
  is unstable on 1.89. Keep both toolchains in the compatibility checks.
  The target inventories exclude the unused `tower-http` dependency.
- `dbs/0.2.0-dev` remains provisional. Keep the six historical
  [signed originals](../corpus/2026-08/) unmodified. Verify them under
  their original model before inspecting any alternative weights.
- The initial CPU and memory study used `cpu.mixed@1.2.1` and
  `memory.bandwidth@4.0.0`. Use the [offline study](FIELD-STUDY.md) for
  five separate physical hosts. Record workload versions and comparability
  fingerprints. Never mix the old first-touch variants or a diagnostic
  executable with the release series.
- The [v4 memory budget](experiments/2026-12-15-memory-reserve.md)
  covers the greater of resident evidence and a
  proportional growth allowance. Preserve the v3 rules for their original
  results. If the catalogue, projected duration or retained evidence costs
  change, review the [forecast cases](../benchmarks/memory/reservation-v4.csv)
  and the independent [reader](../crates/darcbench-report/src/evidence/memory/reservation.rs)
  before assigning a compatible workload version.
- The [experiment notes](FIELD-EVIDENCE.md) distinguish paired diagnostics,
  synthetic inputs, disposable guests and the public corpus. Intermediate
  source identifiers and binary digests in lab notes refer to development
  snapshots. Some snapshots are retained privately. Use the tested merge
  commit and its own artifact hashes for new measurements.
- A local rehearsal exercised all 23 study metrics and independent event
  replay inside an isolated guest. It only validates the procedure. The
  physical study and [DARC-REF-1 qualification](CALIBRATION-RUNBOOK.md) are
  outstanding. Treat missing sensors, limited CPU visibility and findings
  about active services as reasons to investigate before placing load.
- The field helper checks for cache domains before starting, then
  compares the signed topology with the preview. It records the last
  thermal check before load and stops if a sensor identity or critical
  limit changes. The [field protocol](FIELD-STUDY.md#stop-conditions-and-retained-evidence)
  distinguishes startup limits from the runtime cancellation thresholds.
- Recheck [the CI workflow](../.github/workflows/ci.yml) on the exact
  revision before distribution. It reconstructs each archive on a matching
  native runner before testing it. A GitHub Actions artifact is temporary.
  A public release requires a separate tag and release decision.

## Next engineering decisions

1. Compare all five per-host medians with their first-seven counterparts,
   by metric, including unstable and degraded observations. Evaluate
   between-run dispersion, pass counts, timing errors and thermal coverage.
   Repeat contested findings with counterbalanced fixed and adaptive runs.
2. Replicate the [worker comparison](experiments/2026-12-15-memory-workers.md)
   on multiple NUMA topologies with fixed work. Keep the current minimum
   pass policy until there is evidence for a versioned alternative.
3. Compare SHA acceleration, category sensitivity and loopback copy
   throughput against independently driven web service results. Keep
   network observations route-specific. Preserve the existing score model.
4. Check the two-member [RAID1 binding](experiments/2026-12-15-storage-evidence.md),
   physical storage, container store capacity and runtime provisioning before
   an authorised full Deep campaign. Unsupported stacks remain unresolved.
   All external traffic and container access require explicit provisioning.
   Preserve failed attempts and verification output.
5. For any change, record the hypothesis, frozen build, paired observations,
   uncertainty, costs and decision. Keep operational details, signing keys,
   raw private results and unsuccessful attempts under operator control.
