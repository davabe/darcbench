# DARCBench control plane

Two entry points share the same validation and scoring code.

- `darcbench-rescore` checks local files and produces NDJSON or an offline view.
- `darcbench-control` runs the [private history preview](PRIVATE.md), with
  team keys, agent enrolment, resumable uploads, a PostgreSQL queue and an
  [HTTP API](openapi.yaml) bound to a Unix socket. No public service is enabled.

For an existing private instance, [upgrade the schema and revalidate](PRIVATE.md#upgrade-and-revalidate-private-history)
before using new results. Preserve the database and object store as a pair.

## Rescore a corpus

From the repository root, run the following command to reproduce the field
corpus under the current model.

```bash
cargo run --locked --release -p darcbench-rescore -- corpus/2026-08/*.json > scores.ndjson
```

The default model is `dbs/0.3.0-dev`. Network remains a separate diagnostic
outside its local total. Pass `--model dbs/0.1.0-dev` or
`--model dbs/0.2.0-dev` after the separator to select a historical model.
For reproducible batches, pin the target explicitly. An unsupported target
exits with code 2 before reading inputs.

The worker reads one regular file at a time, up to 32 MiB per file. It checks
the signature and independently recomputes the original score card with the
model named in the bundle. It checks each headline against the recorded
median. For metrics with repetitions it also rebuilds the summary, ignoring
warm-ups and following the producer's treatment of failed attempts.
Historical summaries may lack MAD. Some metrics, including storage p99, have
no retained repetitions. The output counts these separately. This check
cannot establish that the machine actually performed the work.

Only after these checks does the target model run. The worker writes one
NDJSON record per argument, in order. The one-based `input` field identifies
the file without printing local paths.

- `rescored` includes the signed `original` card, the newly computed `rescored`
  card, the canonical source bundle digest, the run id, the validator version,
  the independently computed `source_state`, `verification_scope` set to
  `bundle_only` and both metric counts. The worker does not check event logs.
- `rejected` includes an error code and no score cards. A score mismatch
  identifies the field. An inconsistent metric identifies the zero-based
  module and metric positions in the source arrays.

Exit code 0 means all files passed. Code 3 means at least one was rejected.
Output failures stop the batch with code 1. Repeating an input produces a
record for each occurrence. Keep the immutable source bundle for verification.
The derived card has no agent signature and grants no verification tier.
`Partial` and `Custom` results remain useful for analysis. Neither is rankable.

## Explore a batch visually

```bash
cargo run --locked --release -p darcbench-rescore -- --html corpus/2026-08/*.json > history.html
```

Open the file offline to compare the original and recalculated cards, or
select two runs to see both under one target model. Each category uses its
own scale. A missing score is shown as a dash. The view never ranks runs.
It accepts at most 50 input files and keeps each input's ordinal in the
index, including rejected files. Repeated copies of the same verified
bundle appear once in the selectors. If different verified bundles
share a run ID, every record with that ID is marked as a conflict and
excluded from comparisons. The NDJSON output still records each
verification independently.
Choose **Print / PDF** to open the browser print dialog for the current
selection. Use A4 portrait and disable browser headers and footers to avoid
printing a local file path. The printed sheet shows the selected run IDs,
UTC timestamps, profile, metric coverage and model versions. It omits the
rest of the index. The HTML still contains every run in the snapshot, so
share only the PDF if the other runs are private.

The Barlow Condensed font comes from the DARCBench site and includes its
[OFL licence](view/BarlowCondensed-LICENSE.txt) in every export.

## Service design

[ADR-0010](../../docs/adr/0010-control-plane-deployment.md) describes how this
worker fits into the planned hosted service. The CLI assumes a local operator
selects input files. Public ingestion will need separate authentication,
tenant isolation and admission limits before any job is enqueued.

- **Stateless HTTP service in Rust**, reusing `darcbench-scoring` and
  `darcbench-report`. Both sides use the same versioned scoring code.
- **PostgreSQL** for entities and derived scores; **S3-compatible object
  storage** for immutable raw bundles.
- **PostgreSQL-backed queue** for validation and rescoring. Rescoring a corpus
  under a new scoring model is a batch job, not a request.
- **OpenTelemetry** traces and metrics.
- **Container images**, deployable to any orchestrator, with no managed-service
  dependency - the AGPL promise in [ADR-0009](../../docs/adr/0009-licensing.md)
  is meaningless if self-hosting is impractical.

## The security property that shapes it

**The agent initiates every connection.** The control plane never connects
inward to an agent. A remote run is a job the agent picks up, not a command
pushed to it - which is what keeps "no unauthenticated remote command execution"
true by construction even in connected mode.

## Licence

AGPL-3.0, unlike the Apache-2.0 agent. See
[LICENSE-STRATEGY.md](../../LICENSE-STRATEGY.md).
