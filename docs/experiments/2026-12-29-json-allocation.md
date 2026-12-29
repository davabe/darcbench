# JSON output allocation in cpu.mixed 2.0.0

## Decision

The CPU module times one new allocation for the serialised output per
operation, sized from the reference encoded in setup. It still writes all
64 records and parses their pre-encoded equivalent. Both worker shapes
use the [same implementation](../../crates/darcbench-core/src/workloads.rs).
Allocation cost changed, so run comparison requires a new CPU major.
Existing reports retain the original evidence, model and scores.

## Diagnosis

On the static x86-64 build with Zig 0.16.0, otherwise similar periods
of single-worker JSON processing sometimes had very different rates.
The slow periods coincided with large numbers of anonymous mappings,
minor page faults and growth in resident memory. The sizes of mappings
and partial unmaps were consistent with the allocation of 64 KiB slabs.
The process could retain this memory after its rate recovered.

Two separate controls removed the observed pattern in the tested cases.

- Reserving the entire output up front kept the allocator and JSON parser
  unchanged. Starting one byte short allowed the pattern to recur.
- A diagnostic-only allocator build disabled the search across free lists
  while keeping the original serialisation. The distributed toolchain
  keeps its upstream allocator and search policy.

This isolates buffer growth interacting with allocator state. It does
not establish a permanent leak or explain every historical slow sample.
Different linkers and allocation policies can behave differently even
when they both produce a static musl executable.

## Repeat the checks

1. Run `cargo test --locked -p darcbench-core --lib workloads::tests::json_`.
   The fixtures check byte equality, a different document size, capacity
   and an incorrect reference length. They require no timing thresholds.
2. On a dedicated physical host run the [private timing diagnostic](2026-12-28-json-timing.md).
   Retain the exact source, compiler, link method and executable digest.
   Watch for sustained minor faults per operation and resident growth.
   Keep early stops and missing readings visible.
3. For an allocation sensitivity experiment use new processes and vary the
   initial heap layout before constructing the document. In the exploratory
   test, SplitMix64 seeds 0 through 47 selected up to 299 vectors with sizes
   from 16 to 16,384 bytes in powers of two. Drop a subset before setup.
   Compare identical seeds with different starting capacities in balanced
   order. Use two warm-ups and five measurements of 256 operations. Count
   thread minor faults over the measured work. More than five per operation
   on average was an exploratory flag, never a score or acceptance rule.
4. Check both shapes inside the actual agent with its normal calibration,
   other CPU kernels and background activity. Restrict external counters
   to the test process. Correlate samples with the signed event timeline.
   Process RSS includes other workloads and can miss brief peaks.

The field protocol and [reference qualification](../CALIBRATION-RUNBOOK.md)
are separate. Do not publish raw machine data, diagnostic traces or keys.
