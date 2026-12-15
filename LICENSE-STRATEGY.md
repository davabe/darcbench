# Licensing strategy

**Decision:** open core. Apache-2.0 for everything an operator runs; AGPL-3.0
for the hosted control plane; CC BY 4.0 for the methodology.

Full reasoning and rejected alternatives: [ADR-0009](docs/adr/0009-licensing.md).

## What is licensed how

| Component | Licence |
|---|---|
| `crates/darcbench-protocol` | Apache-2.0 |
| `crates/darcbench-inventory` | Apache-2.0 |
| `crates/darcbench-scoring` | Apache-2.0 |
| `crates/darcbench-core` | Apache-2.0 |
| `crates/darcbench-characterise` | Apache-2.0 |
| `crates/darcbench-modules` | Apache-2.0 |
| `crates/darcbench-report` | Apache-2.0 |
| `crates/darcbench-agent` | Apache-2.0 |
| `apps/web` | Apache-2.0 |
| `apps/control-plane` (Phase 5) | AGPL-3.0, commercial available |
| Benchmark methodology and scoring formulas | CC BY 4.0 |

## Why

**Apache-2.0 on everything an operator runs.** A benchmark nobody can run freely
does not become a standard, and a standard is the only thing worth owning here.
Apache removes every objection a hosting provider's legal team could raise about
deploying the agent across their fleet, and its explicit patent grant matters for
a project publishing a methodology.

**AGPL on the control plane.** This is the open-core boundary. The value of the
hosted product is *operating* it — the leaderboard, the verification service, the
accumulated corpus — not the source. AGPL means a competitor cannot run a closed
fork as a service, while anyone can self-host for their own fleet. For that
promise to be real, self-hosting must be practical, which is why ADR-0010 forbids
depending on any managed service.

**CC BY on the methodology.** A benchmark whose scoring is a black box is a
marketing instrument. Publishing the formulas separately means anyone can
reimplement the model and check our arithmetic — and that verifiability is
precisely what makes the scores worth anything.

## What you may do

- Run the agent anywhere, including commercially, including as a hosting
  provider on your own fleet.
- Modify it, fork it, embed it, redistribute it.
- Implement the scoring model yourself and check our numbers.
- Self-host the control plane for your own infrastructure.

## Control plane

The [control-plane manifest](apps/control-plane/Cargo.toml) specifies
[AGPL-3.0-only](https://spdx.org/licenses/AGPL-3.0-only.html).
See section 13 for network interaction with modified versions. The Linux
agent archives omit the control plane. The repository [licence](LICENSE)
covers the agent and its first-party code.

## Third-party licences

- The storage workload is implemented in the agent. Neither fio nor
  sysbench is required or bundled. Some development experiments use fio
  as an independent comparison tool.
- No proprietary benchmark executable is included.
- The Linux candidate archives contain target-specific third-party
  notices, Rust copyright information and a CycloneDX inventory. CI
  checks the locked Rust graph and the dashboard inputs against the
  [distribution files](distribution/). Review changes to dependencies,
  native runtime components, notices and inventory digests together.

## Trademarks

"DARCBench", "DARC//BENCH" and the Tombatossals Softworks name and marks are not
licensed by the code licences above. A fork may use the code; it may not present
itself as DARCBench. This exists so that a "DARCBench score" means one thing.

## Contributions

Contributions are accepted under the licence of the file being modified. There
is no CLA — it is friction for contributors, and we would rather have the
contributions. The consequence is that relicensing would require contributor
consent, which is an acceptable constraint.
