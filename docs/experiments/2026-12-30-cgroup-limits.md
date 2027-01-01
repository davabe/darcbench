# Checking resource limits during a memory run

The x86-64 Linux guests used two emulated CPUs, 4 GiB of RAM, no
network adapter and an unprivileged workload account. The guest
controller placed the account in a nested cgroup v2 hierarchy with
swap disabled. Each Quick run selected only `memory.bandwidth` 4.0.0.
These observations exercise admission and replay. They provide no
physical throughput or calibration measurements.

| Parent / child memory.max in MiB | Parent CPU quota | Selected workers | Effective limit in MiB |
|---|---|---:|---:|
| 64 / 180 | Unlimited | 2 | 64 |
| 192 / 72 | 1 CPU | 1 | 72 |
| 128 / 256 | Unlimited | 2 | 128 |

Each fixed-limit run emitted thirteen warmups and 65 measured
samples. A separate reader reproduced the rates from payload sizes,
pass counts and durations. It also checked the pointer chase step
count and the buffer budget. The small working sets triggered the
cache contamination warning.

## Changes after admission

With a 128 MiB parent and 256 MiB child, the controller waited for
the run to start and the group's current usage to exceed 11 MiB.
It then lowered either the parent or the child to 64 MiB. Both
attempts stopped before allocating the next pair of buffers. Neither
group reported an out-of-memory kill.

The signed logs retained four warmups and twenty measured sample
events through `sequential_write.multi`, repetition five. The module
failed, the run stopped and the verdict remained invalid. Neither
attempt produced a completed metric. A change after an allocation
check can still affect the allocation itself.

In a separate run the controller changed the parent quota from two
CPUs to 0.75 CPU for 2.8 seconds and restored it. The completed
attempt retained a CPU allocation warning. A shorter change between
sampler reads can go unseen.
