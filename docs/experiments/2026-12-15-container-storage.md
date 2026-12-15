# Filesystem admission for local container deployments

**Question.** Can a large free-space reading for the work directory hide a
full image store or a separate staging filesystem?

## Method

Use disposable, network-isolated Linux guests with cgroup v2 and local
container engines. Mount independent tmpfs filesystems for the engine store
and scratch area. For rootless Podman also mount its image-copy directory
separately. Run the unprivileged agent with
`--profile quick --modules deployment.container`. Use no live daemon,
registry, block device or persistent image cache from the development host.

Sample available 4 KiB blocks with `stat -f` at roughly 0.5 second intervals.
For each filesystem subtract the lowest observed availability from the
initial reading. Count the greatest observed change over the monitored runs.
The baseline includes runtime bookkeeping. Sampling can miss short peaks.
These observations are estimates of simultaneous footprint. They cannot
determine storage traffic or provide a universal upper bound.

| Engine | Runs with samples | Scratch peak (MiB) | Store peak (MiB) | Separate copy peak (MiB) |
| --- | ---: | ---: | ---: | ---: |
| Docker 29.1.3, overlayfs and containerd snapshotter | 3 | 36.19 | 72.43 | — |
| Rootless Podman 4.9.3, overlay | 2 | 36.34 | 36.23 | 18.21 |

All five completed and verified. The fixture is approximately 18 MiB. Its
context and export can coexist. The store can hold compressed and unpacked
copies. Keep allowances of 48 MiB for scratch, 96 MiB for the store and
32 MiB for separate image staging where used. Add simultaneous roles sharing
a filesystem and retain 2 GiB of free space on each filesystem. Check the
full store allowance again before each image operation because removal can
leave cached layers. This experiment does not validate WordPress sizing.

## Negative controls

Reduce capacity only on guest tmpfs mounts. Exercise a store with 2,127 MiB
available under each engine, a Podman copy area with 2,064 MiB available and
a separately mounted Docker build directory whose capacity cannot be proved.
In two further Docker tests shrink the guest store after activity starts.
A later check sees only 2,081 MiB available.

All six runs stopped, cleaned up their workload resources and retained an
invalid verdict. Signature, score recomputation, evidence and event replay
remained consistent. The CLI returned 1 for the failed workloads and 3
when verifying their invalid verdicts. A separate guest setup failed before
a usable measurement and is excluded from the six controls.

The tests under `crates/darcbench-modules/src/container/space.rs` cover
shared roles, exact thresholds, absent locations and changed devices.
A successful check cannot reserve blocks against a concurrent writer.
