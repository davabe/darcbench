# Competitive analysis

Reviewed 2026-12-15 against primary sources and the DARCBench server engine in
this tree. This is a comparison of methods. No third-party suite was run and
no performance ranking can be inferred from it. Links to project branches
describe the revision available on the review date. A reproducible experiment
must record the exact revision it actually ran.

**Start with the question the number answers.** A CPU chart can help select
machines for a trial. To choose between them for WordPress, compare the same
fixture, stack and endpoints on both machines. To investigate a slow commit,
separate the cost of executing transactions in memory from the cost of
flushing data to storage. Combining these questions into one number loses
the evidence needed to diagnose a difference.

## CPU, memory and system scores

| Source | What the published method measures | What can be compared with DARCBench |
|---|---|---|
| [Geekbench 6 internals, CPU sections](https://www.geekbench.com/doc/geekbench6-benchmark-internals.pdf) | Paired single-core and multi-core workloads. Threads cooperate on a shared task. Workload scores form geometric means within groups, then a weighted arithmetic mean combines groups. | Compare the direction of single-thread changes on the same hosts. DARCBench gives each worker independent work, so a scaling difference can reflect the parallel model. |
| [Geekbench 7 release](https://www.geekbench.com/blog/2026/07/geekbench-7/) and [processor chart](https://browser.geekbench.com/processor-benchmarks) | The multi-core suite selects tasks that use multiple threads in the applications being modelled. The chart anchors 2,500 points to a Ryzen 7 7700. Geekbench 6 used a Core i7-12700 system for the same number. | Keep both benchmark generation and reference identity with each result. Even the same numeric anchor can describe different hardware and different work. |
| [PassMark PerformanceTest CPU tests](https://www.cpubenchmark.net/cpu_test_info.html) and [chart notes](https://www.cpubenchmark.net/graph_notes.html) | Individual tests include compression in KB/s and prime search in operations/s. The CPU charts aggregate submitted measurements by processor type. | The chart gives model-level context. A specific VM's quota, storage and competing load require a per-run record. Even two compression rates need matching inputs, codec settings and byte units. |
| [SPEC CPU 2017](https://www.spec.org/cpu2017/Docs/overview.html) and [SPEC CPU 2026](https://www.spec.org/cpu2026/docs/overview.html) | SPECspeed measures time relative to a reference. SPECrate accounts for concurrent copies. Both generations describe selecting the median of three runs or the lower ratio of two, then taking a geometric mean. Base and peak use different compilation rules. | Distinguish elapsed time from aggregate throughput. Match the suite generation, metric and tuning rules before comparing published results. Compiler settings belong in the evidence record. |
| [BYTE UnixBench](https://github.com/kdlucas/byte-unixbench) | On multiprocessor systems the default runs selected programs with one copy and then one per CPU. Individual tests are indexed against a baseline and combined into a system index. | The copy-count experiment is close to the question asked by `cpu.mixed`. Compare scaling within each tool. The program mix and reference differ. |
| [STREAM run rules](https://www.cs.virginia.edu/stream/ref.html) | Streaming kernels measure memory traffic. The general sizing rule applies to **each array**, using the greater of one million elements and four times the aggregate last-level cache in use. | A Triad comparison needs array sizes, cache topology, threads, placement, bytes counted per iteration and matching units. A shared kernel name alone cannot establish equivalence. |

DARCBench's [CPU module](../crates/darcbench-core/src/cpu_mixed.rs) calibrates
repetition length and measures SHA-256, DEFLATE, JSON round trips, integer
sorting and matrix multiplication in both shapes. The
[memory module](../benchmarks/memory/memory.bandwidth.json) sizes the streamed
working set using cache information and limits it by available memory. It
reports a cache-resident control. When the memory budget forces the working
set below the credibility threshold, the cache warning matters as much as the
reported throughput.

The [scoring model](../crates/darcbench-scoring/src/model.rs) normalises
metrics against a [provisional reference](../crates/darcbench-scoring/src/reference.rs)
anchored at 1,000. It uses weighted geometric means, adjusts the total for
stability and caps it at four times the weakest measured category. A partial
total can be displayed when required categories are missing. Check its
standard status and the run verdict before comparing totals. There is no
conversion from a Geekbench, CPU Mark, SPEC or UnixBench score to this scale.

## Test orchestration and evidence from real systems

| Source | Evidence available | Implication for a comparison |
|---|---|---|
| [Phoronix Test Suite manual](https://github.com/phoronix-test-suite/phoronix-test-suite/blob/master/documentation/phoronix-test-suite.md) | Profiles define individual tests. Suites compose them. `DynamicRunCount` can add trials when spread exceeds a threshold, with controls for long-running tests. | Compare the profile, arguments, actual trial count and stopping rule. A test name and a final mean omit why a noisy run took longer. |
| [OpenBenchmarking.org integration](https://raw.githubusercontent.com/phoronix-test-suite/phoronix-test-suite/master/documentation/phoronix-test-suite.md) | The PTS maintainers describe a repository for profiles, suites and shared results. A result identifier can drive a side-by-side rerun. Profiles can change independently of the runner. | Preserve the identity of the workload separately from the agent release. Resolve a comparison to the underlying run and inspect settings and logs before treating it as a repeat. |
| [Hardwareluxx Xeon 6700E review, benchmark page](https://www.hardwareluxx.de/index.php/artikel/hardware/prozessoren/64422-intel-xeon-6700e-serie-144-efficiency-kerne-im-test.html?start=2) | This editorial comparison specifies two-socket platforms, memory populations and PTS workloads. It includes STREAM, a Linux 6.8 kernel build and PostgreSQL 16 at scale 100 with 1,000 clients. | Use this article to design a topology study. Its PostgreSQL latency is measured at a different scale, version and concurrency from DARCBench. The findings apply to this particular hardware and test matrix. |
| [VPSBenchmarks sustained CPU trial](https://www.vpsbenchmarks.com/trials/vultr_performance_trial_31Jul2026/endurance_runs) | This trial describes a 24-hour CPU loop targeting at most half of each core. It examines how much CPU performance remains available over time. | Match elapsed time and duty cycle when investigating retention. A short full-load test and a long partial-load test can encounter different credit, scheduling and thermal conditions. |
| [ServerScope alpha announcement by its author, July 2016](https://lowendtalk.com/discussion/88580/new-version-of-serverscope-io-is-here) | The author describes changes to disk tests, selection among 15 Speedtest servers and a CacheFly download. | Historical evidence only. Endpoint selection can change the result. This announcement supplies neither a current specification nor enough detail to reconstruct which paths were excluded. |

The DARCBench [profile policy](../crates/darcbench-core/src/module.rs) and
[repetition loop](../crates/darcbench-core/src/harness.rs) allow one extra
batch for unstable CPU and memory metrics in Standard and Deep. The original
observations remain available. The rule does not extend network or storage
budgets. [Endurance analysis](../crates/darcbench-scoring/src/sustained.rs)
uses complete cycles and needs at least two to report retention. A decline
alone cannot distinguish throttling from other contention.

## Storage and network paths

**[YABS](https://github.com/masonr/yet-another-bench-script)** orchestrates
fio, iperf3 and Geekbench, offers test selection and can emit JSON. The
[reviewed fio invocation](https://github.com/masonr/yet-another-bench-script/blob/master/yabs.sh)
uses two jobs, a requested depth of 64 per job and a 50/50 random mix. Check
which test actually completed, since the script also contains a sequential
fallback. Its mixed IOPS cannot be substituted for
`storage.mixed/random_mixed_4k.qd16`.

**[fio](https://fio.readthedocs.io/en/latest/fio_doc.html)** distinguishes
requested queue depth from the depth actually achieved. Its documentation
also distinguishes direct I/O from periodic synchronisation. DARCBench uses a
[native file workload](../crates/darcbench-modules/src/storage_mixed.rs).
Its deep mixed test uses 16 synchronous workers, 4 KiB operations and a
70/30 read/write mix. Check whether direct I/O was available. Buffered
fallback changes the interpretation. Compare flush latency separately from
write throughput.

**[iperf3](https://software.es.net/iperf/invoking.html)** measures transport
throughput between cooperating endpoints. DARCBench's
[network module](../crates/darcbench-modules/src/network_transfer.rs) reports
DNS, TCP connection, TLS handshake, first byte and HTTPS download performance
on allowed paths, with one and four streams. Its budget counts decrypted
HTTP response bytes. Protocol overhead and other traffic can increase the
provider's byte count. Keep path, direction, time and stream count visible.
These downloads cannot establish upload speed or the capacity of every route
from the server.

## Database and web workloads

- **[sysbench](https://github.com/akopytov/sysbench)** supports scripted
  database workloads, event-rate control, latency percentiles and histograms.
  Its [OLTP options](https://github.com/akopytov/sysbench/blob/master/src/lua/oltp_common.lua)
  include table size. Compare a named script, transaction mix, dataset,
  concurrency, rate and duration. An event in one script may execute a
  different sequence of SQL statements from a pgbench transaction.
- **[PostgreSQL 17 pgbench](https://www.postgresql.org/docs/17/pgbench.html)**
  includes queueing from the scheduled start in rate-limited latency.
  [DARCBench OLTP](../crates/darcbench-modules/src/database_oltp.rs) uses
  scale 10, eight clients for unrestricted throughput and four clients at
  200 transactions/s for latency. Each phase lasts 20 seconds. Client and
  server share a container and the database lives on tmpfs. Check schedule
  lag and failures before interpreting results. The two estimated p95 values
  use mean plus 1.645 standard deviations. Either can overestimate or
  underestimate the observed percentile.
- **[Redis benchmark guidance](https://redis.io/docs/latest/operate/oss_and_stack/management/optimization/benchmarks/)**
  explains the effect of pipelining. [DARCBench cache](../benchmarks/database/database.cache.json)
  runs Valkey and distinguishes ordinary GET from GET at pipeline depth 16.
  Compare the same server, command, clients, key space, value size and pipeline
  depth. The idle round-trip probe answers a different question from latency
  under load.
- **[wrk2](https://github.com/giltene/wrk2)** measures latency from the
  intended send time. **[Grafana k6](https://grafana.com/docs/k6/latest/using-k6/scenarios/concepts/open-vs-closed/)**
  distinguishes independent arrivals from iterations paced by completion.
  [DARCBench static HTTP](../crates/darcbench-modules/src/web_static.rs)
  measures closed-loop capacity and runs a separate scheduled latency phase
  against its own origin. Match the offered requests/s, object size, TLS and
  connection reuse. Two hosts tested at equal fractions of their own capacity
  can be serving different absolute loads.
- **[DARCBench WordPress](../crates/darcbench-modules/src/wordpress_site.rs)**
  starts its own stack without a page or object cache, verifies a generated
  fixture, times individual page requests and measures homepage capacity
  separately. A dashboard timing requires authentication. The page
  medians describe this fixture on loopback. They cannot predict the tail
  latency of a production site with different plugins, caches or request
  arrivals.

**Naming rule.** PostgreSQL describes its default transaction as loosely based
on TPC-B. [HammerDB](https://www.hammerdb.com/docs/ch03.html) separately
names its TPC-C-derived workload TPROC-C. Keep DARCBench results labelled
with their own metric and workload. Never report them as TPC-B, TPC-C,
tpmC or SPEC results.

## Engineering opportunities and acceptance tests

These are proposals for controlled validation. They introduce no runtime
dependencies, third-party traffic or changes to scoring.

| Priority | Experiment | Evidence needed before adopting a change |
|---|---|---|
| 1 | Check QD1 storage against a matched fio job on a disposable test volume. Then compare the 16-worker shape separately. | Record block size, read mix, fixture size, direct mode, worker count, achieved depth, warm-up and flush policy. Compare raw rates with repeated-run spread. Investigate systematic gaps before adjusting a reference. |
| 2 | Check the OLTP approximation against a separate instrumented pgbench trial. | Retain per-transaction latencies, compute an empirical p95 and measure logging overhead in paired runs. Report signed estimation error in both directions. Give a measured percentile a distinct metric key and calibration. |
| 3 | Test static HTTP at a common absolute arrival rate on two hosts, alongside the existing capacity-relative phase. | Record attempted, completed, late and failed requests, plus injector saturation. Use a controlled origin. Keep the experimental series separate until its version and comparison rules are defined. |
| 4 | Compare CPU scaling and memory traffic across one- and two-socket hosts and constrained VMs. | Record thread count, CPU quota, compiler target, socket and NUMA layout, memory population and actual working set. Verify that cache-limited runs remain distinguishable from DRAM measurements. |
| 5 | Repeat the same profile at different times on the same VM. | Retain all runs, elapsed time, duty cycle and complete-cycle counts. Check whether a change persists across trials before attributing it to the provider. |

For each experiment retain one record per run, including tool and workload
versions, raw units, exclusions and machine context. A useful report lets the
reader move from a summary to this evidence offline. The design assumption
behind [Public results](PUBLIC-RESULTS.md) is that a benchmark people enjoy
reading gets run. Its usefulness still depends on whether a reader can
reconstruct the comparison.

DARCBench can [sign a bundle](../crates/darcbench-report/src/signing.rs),
[check retained samples](../crates/darcbench-report/src/evidence.rs) and
[recompute scores](../crates/darcbench-report/src/validate.rs) for a supported
model. An agent signature binds the data to a key. It cannot independently
establish which physical machine executed the work. A summary-only phase
also lacks the individual observations required to reconstruct its
distribution. Keep these distinctions visible when interpreting a verified
result.
