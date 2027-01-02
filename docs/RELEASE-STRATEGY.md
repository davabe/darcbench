# Release strategy

## Versioned artifacts

| Artifact | Version for the local candidate | What changes it |
|---|---|---|
| Agent and workspace packages | `0.3.0-rc.3` | A software release |
| Event protocol | `darcbench.events/1` | A breaking event contract change |
| Bundle schema | `darcbench.bundle/1` | A breaking result format change |
| Scoring model | `dbs/0.3.0-dev` | A change to score computation |
| Validator | `dbv/0.5.0` | New evidence checks or verdict rules |

Module versions are recorded separately. A changed workload can break
comparability even when the scoring model stays fixed. For example,
`storage.mixed@2.0.0` changes the data written by the fixture. Check module
versions and recorded comparability facts before combining measurements.

`ScoringModel::for_version` resolves the original signed score card first.
The reader retains `dbs/0.1.0-dev` and `dbs/0.2.0-dev` and rejects an unknown source model.
A successful rescore produces a separate card and preserves the original.
See [ADR-0007](adr/0007-scoring-versioning.md).

## Channels

| Channel | Audience | Intended checks |
|---|---|---|
| `nightly` | Developers | Passing CI |
| `beta` | Early adopters | Passing CI and end-to-end checks on both architectures |
| `stable` | General use | Beta soak and no open critical issues |

The workflow distinguishes a prerelease by the SemVer suffix. A published
candidate gets GitHub's prerelease flag and `--latest=false`. The workflow
does not maintain separate nightly and beta feeds. Local results remain
unranked on every channel.

## Pre-1.0 policy

**Local candidate.** `0.3.0-rc.3` is the target for local preparation.
This work creates no Git tag, GitHub release, remote approval or artifact
attestation. Record the actual commit, working tree changes, toolchain,
targets and checks run when evaluating a candidate. An untested target or
skipped integration remains an open check. Once the version and dated
[change log](../CHANGELOG.md) entry are in place, validate them locally with
`./scripts/release-notes.sh 0.3.0-rc.3 --check-workspace`.
Document each workload once in the selected dated section as
`module.id@X.Y.Z` in backticks. The check binds those versions to the
catalogue and compares the agent, workspace dependencies, lockfile and
dashboard versions. To extract a historical section, omit
`--check-workspace`. Run `python3 -I scripts/test-release-notes.py` to
exercise the rejection cases.

The agent is still `0.x`. Minor releases can include breaking changes, which
are listed in the change log. Event and bundle contracts retain their own
major versions. A prerelease suffix confers no measurement verification tier.

**The 1.0 requirements remain separate.** They include calibrated scoring
(`dbs/1.0.0` with `calibrated: true`), completion of the Phase 2–4 modules,
an external security audit, arm64 release parity and a stable documented API.
The current model uses provisional references. See the
[calibration runbook](CALIBRATION-RUNBOOK.md) and [roadmap](ROADMAP.md).

## Pipeline

The following describes the configured workflows. Their presence in a
checkout gives no evidence that a particular revision passed them.

1. [CI](../.github/workflows/ci.yml) runs on pull requests, pushes to
   `main` and calls from the release workflow. It checks the pinned Rust
   version, formatting, Clippy, locked release tests and the portable crates
   on Windows and macOS. The declared Rust 1.89 workspace build is blocking.
   Linting with the latest stable compiler is advisory.
2. The web job checks the pnpm version from
   [package.json](../apps/web/package.json), installs the frozen lockfile on
   Node 24.20.0, builds and tests the dashboard, audits dependencies and
   checks the offline history view. It compares the generated component
   inventory against the repository copy. The Linux end-to-end job checks
   protocol parity, manifests and private history with disposable PostgreSQL.
   CI and both native archive jobs run the [end-to-end script](../scripts/e2e.sh)
   with `--require-dashboard`. The script checks the media types, relative
   asset references and exact bytes of each served asset against the tested
   web build. Local Rust-only builds can use the fallback console.
   Other jobs check documentation, prerelease metadata, Rust advisories,
   licences and dependency policy.
3. [Release](../.github/workflows/release.yml) accepts a pushed version tag
   or an explicit dispatch from `main`. It checks that the commit belongs
   to `main` and that the tag, workspace, local dependency versions,
   lockfile, dashboard version and single dated change log entry agree.
   [Release notes](../scripts/release-notes.sh) accept SemVer with an
   optional prerelease suffix and exclude build metadata.
4. For a prerelease or release invocation the CI build jobs consume the
   tested dashboard. The same archive jobs run on prerelease pull requests
   and on their subsequent `main` revision.
   [build-static.sh](../scripts/build-static.sh) checks the pinned Rust
   compiler and a SHA-256-pinned Zig archive, then builds with `--locked`
   for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.
   Each static agent must pass the [link map checks](ARCHITECTURE.md)
   and match the executable that produced the map.
   These build jobs run on x86-64. The native checks use x86-64 and arm64
   Linux runners respectively.
5. Native checks [reconstruct each archive](../scripts/package-static.sh)
   from its binary, pinned inventory, notices and the checked-out documents
   and field tools for collection, verification and analysis.
   They compare the archive bytes and binary digests, check the
   version, bundled UI and calibration flag, then run the manifest and
   end-to-end checks against the extracted executable. Deterministic archive
   packaging covers member names, modes, ordering, ownership and timestamps.
   The static build remaps Rust source paths and checks for known local
   prefixes. [Paired builds](experiments/2026-12-15-build-reproducibility.md)
   matched across Cargo homes on one host. Independent builders remain
   a Phase 8 goal. The [assembly step](../scripts/assemble-candidate.sh)
   checks each archive against its native job's recorded digest and checks
   both executable digests. The [native replay check](../scripts/check-archive-replay.py)
   also requires both packaged agents to give byte-identical verification
   reports for the pinned historical bundles. Reformatting must preserve each
   report. Editing the total must invalidate both the signature and score.
   The originals must retain their partial verdicts. This check covers the
   signed bundles alone. Separate end-to-end tests exercise event logs.
   Only one digest per platform passes between jobs for this check. Assembly
   stops on a missing record or disagreement.
   A normal push to `main` creates a temporary
   candidate artifact for a prerelease. Tagging and publishing are separate
   operations.
6. Only the publishing job receives repository write and attestation
   permissions. It checks the recorded notes and archive digests, extracts
   the binary bytes for a second digest check and builds the two manifests.
   Before creating a tag or requesting provenance, the job checks for a
   release by tag. An existing release, any draft or an inconclusive API
   response stops the job. A dispatch can create a missing tag. The job
   verifies the tag against the tested commit and requests GitHub build
   provenance for all four assets before creating the release.
   If publication leaves a draft, review its contents and the tag before
   retrying. The workflow never deletes or replaces an existing release or
   draft.

## Field builds

Select the successful CI run for the **exact merge commit** on `main`.
Use a clean private directory. Check the run ID, complete commit SHA and
reviewed handoff digests through a trusted channel. Authenticated users
with repository read access can [download workflow artifacts](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/download-workflow-artifacts)
until expiry. The [GitHub CLI](https://cli.github.com/manual/gh_run_download)
can download the matching archive set.

```bash
gh run download "$RUN_ID" --repo davabe/darcbench --name "candidate-$COMMIT" --dir candidate
(cd candidate && sha256sum --check --strict SHA256SUMS)
```

Verify the external handoff digests before executing any member. The two
[release jobs](../.github/workflows/release.yml) that verify and publish a
tag are outside this field-build path. Do not expect release attestations
for a pull request or a `main` CI artifact. A new commit can change tar
timestamps even if the agent digest is unchanged. Use the
[field protocol](FIELD-STUDY.md) on the selected artifact.

## Artifacts

| Candidate or published asset | Contents |
|---|---|
| `darcbench-v<VERSION>-x86_64-unknown-linux-musl.tar.gz` | Static Linux x86-64 agent, licence, README, change log, field kit, notices and component inventory |
| `darcbench-v<VERSION>-aarch64-unknown-linux-musl.tar.gz` | Corresponding arm64 package |
| `AGENT-BUILD-HASHES` | SHA-256 of each extracted executable, prefixed with `sha256:` and paired with its archive member path |
| `SHA256SUMS` | SHA-256 checksums of both archives and `AGENT-BUILD-HASHES` |

For a published version, verify each downloaded asset with
`gh attestation verify <file> --repo davabe/darcbench` and check the expected
source revision. With all four files in one directory, run
`sha256sum --check --strict SHA256SUMS`. Compare each extracted executable's
digest with its entry in `AGENT-BUILD-HASHES`. A matching hash in a submitted
bundle remains a claim by its signer. See [public results](PUBLIC-RESULTS.md).

The Linux archives include `field-study.py`, `verify-field-study.py`,
`study-field-timing.py`, `check-reference.py`, `FIELD-STUDY.md`,
`study-cycle-windows.py`, its shared reader `recording.py`, `CYCLE-WINDOWS.md`,
`COMPONENTS.cdx.json`, `THIRD-PARTY-NOTICES.txt` and
`RUST-COPYRIGHT.html`. The [inventory generator](../scripts/third-party.py)
produces a [CycloneDX 1.6](https://cyclonedx.org/docs/1.6/json/) list of
target-specific build and runtime inputs. The list can include build-time
components. It cannot establish reachability of a particular function.
CI checks the three generated file hashes against `distribution/`.
Review the inputs and changes before updating these pins.

The configured asset set excludes glibc archives, system packages,
container images, installers and detached signatures. The
[roadmap](ROADMAP.md) tracks independent rebuild work.

## Compatibility guarantees

- Breaking event or bundle changes require a new major. Consumers should
  tolerate additive event fields and kinds as described in the
  [event protocol](REALTIME-PROTOCOL.md).
- The [private preview](../apps/control-plane/PRIVATE.md) checks the exact
  event and bundle identifiers, signature and compact redacted encoding at
  admission. Older signed bundles can remain verifiable locally even when
  they cannot be uploaded. Supporting the current and previous agent majors
  is a future control-plane compatibility target.
- A new score card requires successful verification of the original claim
  and a supported target model.

## Self-update safety (Phase 8)

The proposed updater is opt-in. It downloads to a temporary path, verifies
the signature and checksum, renames atomically, runs `doctor` and rolls back
on failure. Updates must wait for any active run to finish. The agent has
no automatic update check.

## Database migrations (Phase 5)

The private preview has one transactional [initial schema](../apps/control-plane/migrations/001.sql)
for a dedicated UTF-8 database. `init` creates it once. Other commands check
schema version 1. Future migrations should be forward-only, reviewed and
tested on production-shaped data before deployment. Preserve compatibility
with the previous service during rollout and avoid long locks or destructive
drops in the release that stops writing a column.

## Deprecation

Announce a deprecation in `CHANGELOG.md`, keep the feature working for at
least two minor releases, warn at runtime for at least one and remove it in
a major release. An event kind may stop being emitted within a major version.
Readers retain support for that kind.
