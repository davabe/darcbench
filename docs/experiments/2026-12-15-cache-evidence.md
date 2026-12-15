# Read hits in database.cache 2.0.0

2026-12-15 · Functional check of the pinned Valkey tools

**The first GET in 1.x ran on an empty database.** SET and INCR ran before
the pipelined GET, so comparing the two rates confounded batching with the
contents of the cache. Version 2 prepares and verifies the full keyspace
before either read phase. Keep historical and current results separate.
The [implementation](../../crates/darcbench-modules/src/database_cache.rs)
and [manifest](../../benchmarks/database/database.cache.json) retain the six
metric keys, units, directions and scoring weights.

## Guest observation

The check used Valkey 8.1.9 and its client tools from the pinned image
`valkey/valkey@sha256:a038175878d66b9d274fbf8be73c0305e93798b83917647f167e18cef3c71eec`
(amd64 manifest
`sha256:6c54dd3a90f7b0b50ef19a89cb99cbbf7f6e59b9d8909f1bc225b60ca519efc3`).
The x86-64 QEMU guest had no network adapter. The tools used guest loopback,
UID 999, GID 1000, an empty capability bounding set, no new privileges and
a fresh tmpfs at `/data`. The observed `save` schedule was
`3600 1 300 100 60 10000`. The module leaves the image's persistence settings
in place. Any snapshots use the memory-backed directory.

The table shows cumulative `INFO stats` counters. The empty-cache control was
specific to this experiment. Production runs start with the preload.

| Checkpoint | keyspace_hits | keyspace_misses |
| --- | ---: | ---: |
| Fresh instance | 0 | 0 |
| GET on the empty instance | 0 | 100,000 |
| Preload and verification, DBSIZE 10,000 | 10,000 | 100,000 |
| GET on the verified fixture | 110,000 | 100,000 |
| Pipelined GET on the same fixture | 210,000 | 100,000 |

Each measured read phase added exactly 100,000 hits and zero misses.
`redis-benchmark` completed the subsequent SET and INCR phases with positive rates.
The guest exited successfully. This exercise checked command compatibility
and cache state. It did not exercise the Docker or Podman lifecycle, the
unloaded latency probe or the arm64 image. Emulated rates are excluded from
performance comparisons and score calibration.

## Reproduction and retained evidence

Use only a fresh, isolated instance of the pinned image. The fixed
`PRELOAD` script requires an empty database, writes 64 copies of byte
`0x76` to each key from `key:000000000000` through `key:000000009999`,
checks every value with GET and returns the database size. The first counter
snapshot follows verification, excluding its 10,000 reads from both deltas.
Run the same GET twice with 50 clients and 100,000 requests per invocation
using `-d 64 -r 10000 -t get --csv`. Add `-P 16` only to the second invocation.
Take another snapshot after each invocation, outside its timing window.

Subtract the preceding counts from each new snapshot. Missing or decreasing
counters, unexpected deltas or a failed preload invalidate the workload.
Each read phase must have exactly one positive, finite GET rate.
The module records `context.preloaded_keys` and
`context.read_phases`. Each read phase is indexed by its metric key and
records `hits`, `misses` and `ops_per_second`. These aggregates show how
many requests hit. They cannot reconstruct the sequence of keys or establish
that every key was selected during a timed phase.

The offline tests replay valid and malformed transcripts through the same
command sequence, including cancellation between steps. They require no
container runtime, service or network access.

```sh
cargo test --locked --offline -p darcbench-modules --lib database_cache::tests::
```
