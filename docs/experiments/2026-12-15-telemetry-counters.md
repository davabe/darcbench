# Host counter gaps, stacked storage and sampling cost

Reviewed 2026-12-15. These observations describe the instrumentation on
one Linux development host. No workload ran against a production service.
The experiment does not establish a calibration point.

## What went wrong

* A missed host CPU read at the start of a cycle left an interval spanning
  the previous cycle. For a closing window with a missed tick followed by
  25%, 0% and 0% steal, the former mean was 8.333%. In the constructed
  example all 50 stolen ticks in that 200-tick delta belonged to the
  preceding cycle. Recording the span allows the two later readings to
  establish 0%. One later reading alone leaves insufficient evidence.
  The external-load guard can still use the aligned host and process
  interval. Replaying old events preserves the original one-tick rule.
* Treating a failed network read as zero could turn billions of bytes
  accumulated since boot into a single second's traffic on recovery.
  The [new counters](../../crates/darcbench-inventory/src/telemetry/io.rs)
  need two complete reads with the same ordered sources. Either counter
  decreasing on any source invalidates both rates for that group. A lost
  disk read does not reset the network baseline.
* The earlier disk sum included mapped volumes and their underlying disks.
  A paired snapshot showed excess read and write counts when mapped and
  underlying devices were both included. The magnitude depends on the stack
  and workload. Raw cumulative host counters are private.

Reproduce by reading `/proc/diskstats` once. Sum fields 6 and 10, counting
from one. Exclude partitions and loop or RAM devices. For the second sum
also exclude devices with children in `/sys/dev/block/MAJOR:MINOR/slaves`.
A mapped sector can pass through
several layers, including RAID. Whole-device totals still reflect all
users of the devices visible to the kernel. They cannot establish the
physical write amplification of the benchmark. Neither total feeds
`storage.mixed`.

Linux documents [sector units](https://docs.kernel.org/block/stat.html),
[counter resets](https://docs.kernel.org/admin-guide/iostats.html),
[network interface statistics](https://docs.kernel.org/networking/statistics.html)
and [limitations of cumulative I/O wait](https://docs.kernel.org/filesystems/proc.html).
The sampler reuses topology decisions while device numbers, order and names
stay fixed. A replacement preserving those identifiers and increasing counters
can escape detection. Several virtual interfaces can account for the same
traffic. Missing topology withholds disk rates. The first tick in the local
probe marked both groups unavailable. Five subsequent ticks returned both.

## Observer cost

Hypothesis. Reusing topology and names should keep the mean well under the
existing 25 ms smoke-test limit. Compare the parent of the commit adding
`telemetry/io.rs` (A) with its counter implementation (B). Build the locked
inventory library with Rust 1.97.1 in each clean checkout. Use this probe
as `probe.rs` outside the repository.

```rust
use darcbench_inventory::TelemetrySampler;
use std::time::Instant;
fn main() {
    let start = Instant::now();
    let mut sampler = TelemetrySampler::new();
    std::hint::black_box(sampler.sample());
    let init = start.elapsed().as_nanos();
    let mut times = [0u128; 40];
    for t in &mut times {
        let start = Instant::now();
        std::hint::black_box(sampler.sample());
        *t = start.elapsed().as_nanos();
    }
    println!("{init} {times:?}");
}
```

```sh
cargo build --locked --release -p darcbench-inventory
rustc --edition=2021 -C opt-level=3 -C panic=abort -L dependency=target/release/deps \
  --extern darcbench_inventory=target/release/libdarcbench_inventory.rlib probe.rs -o probe
nice -n 12 taskset -c 18 ./probe
```

Pin both executables to the same allowed logical CPU. Execute the sequence
`ABBA BAAB` three times, with 20 ms between processes. The first number
covers initialization and one discarded sample in nanoseconds. The list
contains 40 timed calls. Keep all 960 observations. Group neighboring
processes into the following twelve pairs.

| Pair | Order | A median µs | B median µs | B minus A µs |
|---:|:---:|---:|---:|---:|
| 1 | AB | 1026.0765 | 1079.3220 | +53.2455 |
| 2 | BA | 660.5050 | 667.5410 | +7.0360 |
| 3 | BA | 620.2830 | 643.9415 | +23.6585 |
| 4 | AB | 644.2740 | 634.8915 | -9.3825 |
| 5 | AB | 642.1805 | 627.8315 | -14.3490 |
| 6 | BA | 635.1980 | 622.4145 | -12.7835 |
| 7 | BA | 642.7505 | 625.4740 | -17.2765 |
| 8 | AB | 659.0875 | 651.4765 | -7.6110 |
| 9 | AB | 643.6260 | 658.9455 | +15.3195 |
| 10 | BA | 644.3985 | 658.1005 | +13.7020 |
| 11 | BA | 671.8225 | 667.0230 | -4.7995 |
| 12 | AB | 685.4770 | 664.8260 | -20.6510 |

The paired median change was −6.205 µs, ranging from −20.651 to +53.246 µs.
Leaving out one pair at a time gave −7.611 to −4.800 µs. The pooled mean
increased from 0.6850 to 0.6959 ms. Initialization increased by 0.1420 ms
at the paired median. The maximum B call took 1.6090 ms. Calls were
back-to-back and other development processes ran concurrently. Dependence
within and between pairs makes a general speed claim inappropriate.
Retain the change for counter correctness. None of these observations
alter the scoring model.
