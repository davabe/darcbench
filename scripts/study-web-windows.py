#!/usr/bin/env python3
"""Reconstruct open-loop timing and p99 support for the two Web clock cohorts.

Python 3.10+ stdlib. Independently verify all signatures, scores and event logs
before analysis. Reads the paired guest export. No network or file writes.
"""

import argparse
from collections import Counter
import json
import math
from pathlib import Path
from statistics import median

ORDER = "abbabaabbaababba"


def check(condition, where):
    if not condition:
        raise ValueError(f"Inconsistent data at {where}")


def extent(values):
    return tuple(round(x, 6) for x in [min(values), median(values), max(values)])


def collect(path, profile, arm, versions, runs):
    b = json.loads((path / "bundle.json").read_bytes())
    usage = json.loads((path / "resources.json").read_bytes())
    run = b["run"]
    check(run["state"] == usage["status"] == "completed" and usage["code"] == 0, path)
    check((run["profile"], run["workload_profile"]) == ("custom", profile), path)
    check(run["run_id"] not in runs and b["meta"]["build_profile"] == "release", path)
    runs.add(run["run_id"])
    digest = b["meta"]["agent_build_hash"]
    check(versions.setdefault(arm, digest) == digest, path)
    m, = b["modules"]
    version = "2.0.1" if arm == "a" else "2.1.0"
    check((m["module"]["id"], m["module"]["version"]) == ("web.static", version), path)
    context = m["context"]
    if arm == "b":
        check(context["process_cpu_clock"] == "CLOCK_PROCESS_CPUTIME_ID", path)
    rows = context["latency_attempts"]
    warm, measured = (1, 5) if profile == "quick" else (2, 7)
    check(len(rows) == warm + measured and context["measured_reps"] == measured, path)
    for index, row in enumerate(rows):
        slot = (path, index)
        check(row["warmup"] == (index < warm), slot)
        check(row["rep"] == (index if index < warm else index - warm), slot)
        n = row["completed"]
        check(n + row["errors"] == row["scheduled"], slot)
        if n:
            rank = (99 * n + 99) // 100
            last = row["p99_less"] + row["p99_equal"]
            check(0 <= row["p99_less"] < rank <= last <= n, slot)
            row["above"] = n - rank
            row["slower"] = n - last
        if arm == "b":
            window = row["window_ns"]
            cpu = row["process_cpu_ns"]
            check(0 < window <= row["duration_ms"] * 1e6 + 1, slot)
            check(math.isclose(row["achieved_rate_per_s"], n * 1e9 / window,
                               rel_tol=1e-14), slot)
            if cpu is None:
                check(row["process_cpu_pct"] is None, slot)
            else:
                check(cpu >= 0 and math.isclose(row["process_cpu_pct"], cpu * 100 / window,
                                                rel_tol=1e-14), slot)
    return dict(arm=arm, wall=usage["wall"], cpu=usage["user"] + usage["sys"],
                status=m["status"], warnings=[w["code"] for w in m["warnings"]],
                share=context["latency_load_share"], offered=context["latency_offered_rate_per_s"],
                rows=rows)


def describe(runs):
    for key in ("wall", "cpu", "share", "offered"):
        print(key, extent([run[key] for run in runs]))
    print("status", Counter(run["status"] for run in runs),
          "warnings", Counter(w for run in runs for w in run["warnings"]))
    rows = [row for run in runs for row in run["rows"]]
    pcts = [r["process_cpu_pct"] for r in rows if r["process_cpu_pct"] is not None]
    print("all", len(rows), "missing CPU", len(rows) - len(pcts),
          "CPU %", extent(pcts) if pcts else None)
    if runs[0]["arm"] == "b":
        cpu = [r["process_cpu_ns"] for r in rows if r["process_cpu_ns"] is not None]
        print("CPU ms", extent([v / 1e6 for v in cpu]) if cpu else None,
              "multiples of 10 ms", sum(v % 10_000_000 == 0 for v in cpu),
              "elapsed ms", extent([r["window_ns"] / 1e6 for r in rows]))
    for warm in (True, False):
        segment = [r for r in rows if r["warmup"] == warm]
        print("warm" if warm else "measured", len(segment),
              "successes", extent([r["completed"] for r in segment]),
              "achieved", extent([r["achieved_rate_per_s"] for r in segment]))
        for field in ("scheduled", "completed", "errors", "saturated", "worker_starvation"):
            print(field, sum(r[field] for r in segment))
        for field in ("above", "slower"):
            print(field, Counter(r.get(field) for r in segment))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    root = parser.parse_args().root
    versions, seen = {}, set()
    paths = [root / f"clock-{i+offset:02}-{profile}-{arm}"
             for offset, profile in [(0, "quick"), (16, "standard")]
             for i, arm in enumerate(ORDER)]
    check(set(paths) == {p for p in root.iterdir() if p.is_dir()}, root)
    for i, profile in enumerate(("quick", "standard")):
        runs = [collect(paths[16*i+j], profile, arm, versions, seen) for j, arm in enumerate(ORDER)]
        for arm in "ab":
            print(profile, arm, "ranges are minimum, median, maximum")
            describe([r for r in runs if r["arm"] == arm])
        pairs = [sorted(runs[j:j+2], key=lambda r: r["arm"]) for j in range(0, 16, 2)]
        changes = [100 * (b["wall"] / a["wall"] - 1) for a, b in pairs]
        print("paired wall %", [round(c, 4) for c in changes], extent(changes))
        print("equal offers", sum(a["offered"] == b["offered"] for a, b in pairs))
    check(len(set(versions.values())) == 2, root)
    print("distinct signed runs", len(seen), "builds", versions)


if __name__ == "__main__":
    main()
