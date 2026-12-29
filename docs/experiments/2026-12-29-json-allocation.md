# JSON allocation and repeated CPU cycles

## Decision

Since 2.0.0 the CPU module times one new allocation for the serialised output per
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

## Repeated cycles

The 2.0.0 output fix left a distinct effect. Within a series, repetitions
could agree closely even as later cycles in the same agent process ran at
lower rates. In particular, one physical x86-64 host showed an increase
in data TLB misses and L1 load misses per operation without renewed page
faults. Other single-worker kernels remained stable. Processor event
definitions differ between models. These observations are consistent
with a larger spread of memory accesses across pages, but cannot identify
the exact object or explain every shift.

CPU 3.0.0 keeps the reference bytes and output policy. The input uses a
fixed product schema. Each parse borrows string slices from the reference
and reads every product into one pre-sized vector. The change removes
per-key string ownership and independent map nodes from decoding. This
changes what the workload measures. Keep all three CPU majors separate.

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

5. On a dedicated idle host, check the CPU module alone with an Endurance
   target of three minutes. Compare the first and last cycle medians and
   retain every intermediate cycle. Review both thread shapes, the other
   CPU kernels, thermal telemetry and memory. Repeat in a fresh process.
   A small gap within a cycle cannot establish stability across cycles.

The field protocol and [reference qualification](../CALIBRATION-RUNBOOK.md)
are separate. Do not publish raw machine data, diagnostic traces or keys.
