#!/usr/bin/env python3
"""Audit existing fio 3.36 single-job JSON and per-I/O clat logs, read-only.

Run with one or more JOB.json files. Each must have JOB_clat.1.log next to
it. This script never invokes fio or opens any path named by a job record.
It checks the experiment described in the storage quantiles study. Only
the latency histogram in that experiment is modelled here.
"""

import argparse
import csv
import json
import math
from pathlib import Path
import sys

PERCENTILES = (500, 950, 990, 999)


def midpoint(ns: int) -> int:
    """fio 3.36 uses 64 equal-width bins per octave above 127 ns."""
    shift = max(ns.bit_length() - 7, 0)
    width = 1 << shift
    return ns // width * width + width // 2


def analyze(path: Path):
    doc = json.loads(path.read_bytes())
    if doc["fio version"] != "fio-3.36" or len(doc["jobs"]) != 1:
        raise ValueError(f"{path} requires exactly one fio 3.36 job")
    job = doc["jobs"][0]
    options = job["job options"]
    if job["error"] or options["rw"] not in ("randread", "randwrite"):
        raise ValueError(f"{path} requires successful random reads or writes")
    expected = dict(ioengine="psync", direct="1", bs="4096", numjobs="1",
                    iodepth="1", log_avg_msec="0", norandommap="1")
    if any(options[k] != v for k, v in expected.items()):
        raise ValueError(f"{path} incompatible job options")
    operation = options["rw"].removeprefix("rand")
    group = job[operation]
    data = group["clat_ns"]
    count = int(options["number_ios"])
    if not 1 <= count <= 32768:
        raise ValueError(f"{path} outside this study's operation budget")
    times = []
    with path.with_name(path.stem + "_clat.1.log").open("r", encoding="ascii") as file:
        for row in csv.reader(file):
            ns, direction, size = map(int, row[1:4])
            if (len(times) >= count or ns < 0 or direction != int(operation == "write")
                    or size != 4096):
                raise ValueError(f"{path} invalid completion log")
            times.append(ns)
    times.sort()
    if (not len(times) == data["N"] == group["total_ios"] == count
            or group["io_bytes"] != count * 4096
            or times[0] != data["min"] or times[-1] != data["max"]
            or not math.isclose(sum(times) / count, data["mean"], abs_tol=1e-5, rel_tol=1e-12)):
        raise ValueError(f"{path} completion log and JSON disagree")
    for p in PERCENTILES:
        rank = (count * p + 999) // 1000
        exact = times[rank - 1]
        reported = data["percentile"][f"{p / 10:.6f}"]
        same = reported == midpoint(exact)
        adjacent = rank < count and reported == midpoint(times[rank])
        match = "both" if same and adjacent else "rank" if same else "next" if adjacent else "other"
        yield (path.name, operation, count, p, rank, int(rank < count), exact,
               midpoint(exact), reported, match)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jobs", nargs="+", type=Path)
    args = parser.parse_args()
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(("job", "op", "n", "permille", "rank", "eligible", "observed_ns",
                  "bin_ns", "fio_ns", "bin_match"))
    for path in args.jobs:
        out.writerows(analyze(path))


if __name__ == "__main__":
    main()
