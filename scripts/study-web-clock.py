#!/usr/bin/env python3
"""Compare two process CPU clocks against an enclosing getrusage interval.

Linux, Python 3.10+ stdlib. Reads only this process, with no network traffic.
The timing check is a clock experiment, not a Web capacity measurement.
"""

import csv
import os
from pathlib import Path
import resource
from statistics import median
import sys
import time


def cpu_ns():
    stats = resource.getrusage(resource.RUSAGE_SELF)
    return round(1e9 * (stats.ru_utime + stats.ru_stime))


def ticks_ns():
    fields = Path("/proc/self/stat").read_bytes().rsplit(b")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) * 1_000_000_000 // os.sysconf("SC_CLK_TCK")


def observe(reverse):
    before = cpu_ns()
    if not reverse:
        ticks = ticks_ns()
    clock = time.clock_gettime_ns(time.CLOCK_PROCESS_CPUTIME_ID)
    if reverse:
        ticks = ticks_ns()
    after = cpu_ns()
    return before, ticks, clock, after


def run(index):
    start = time.monotonic_ns()
    first = observe(index % 2 == 0)
    # Small bursts in a 300 ms window reproduce a lightly loaded open loop.
    # The deadline limits wall time even when the process gets preempted.
    until = start + 300_000_000
    while time.monotonic_ns() < until and cpu_ns() - first[3] < 2_000_000:
        pass
    time.sleep(max(0, until - time.monotonic_ns()) / 1e9)
    last = observe(index % 2 == 0)
    wall = time.monotonic_ns() - start
    low = last[0] - first[3] - 2000
    high = last[3] - first[0] + 2000
    row = dict(index=index, wall_ns=wall, lower_cpu_ns=low, upper_cpu_ns=high)
    for ordinal, method in enumerate(("ticks", "clock"), 1):
        cost = last[ordinal] - first[ordinal]
        row[method + "_ns"] = cost
        row[method + "_distance_ns"] = max(0, cost - high, low - cost)
    return row


def main():
    rows = [run(i) for i in range(32)]
    out = csv.DictWriter(sys.stdout, fieldnames=list(rows[0]))
    out.writeheader()
    out.writerows(rows)
    print("CLK_TCK", os.sysconf("SC_CLK_TCK"), file=sys.stderr)
    for name in ("ticks", "clock"):
        values = [r[name + "_ns"] for r in rows]
        gaps = [r[name + "_distance_ns"] for r in rows]
        print(name, "zeros", values.count(0), "outside", sum(g > 0 for g in gaps),
              "median gap ns", median(gaps), "max gap ns", max(gaps), file=sys.stderr)


if __name__ == "__main__":
    main()
