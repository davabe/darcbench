# DARCBench control plane

Phase 5 starts with a batch worker for signed, local JSON files. The hosted
service, storage, registration and queue remain open.

## Rescore a corpus

From the repository root, run the following command to reproduce the field
corpus under the current model.

```bash
cargo run --locked --release -p darcbench-rescore -- corpus/2026-08/*.json > scores.ndjson
```

Pass `--model dbs/0.1.0-dev` after the separator to select the older model.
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
  the independently computed `source_state` and both metric counts.
- `rejected` includes an error code and no score cards. A score mismatch
  identifies the field. An inconsistent metric identifies the zero-based
  module and metric positions in the source arrays.

Exit code 0 means all files passed. Code 3 means at least one was rejected.
Output failures stop the batch with code 1. Repeating an input produces a
record for each occurrence. Keep the immutable source bundle for verification.
The derived card has no agent signature and grants no verification tier.
`Partial` and `Custom` results remain useful for analysis. Neither is rankable.

## Service design

[ADR-0010](../../docs/adr/0010-control-plane-deployment.md) describes how this
worker will fit into the hosted service. The CLI assumes a local operator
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
