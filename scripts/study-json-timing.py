#!/usr/bin/env python3
"""Analyse one private, unsigned, fixed-work experiment. No workload or network."""

import argparse
import json
from pathlib import Path
from statistics import mean, median

ORDER = "ABBABAAB"
COUNTERS = ("thread_cpu_ns", "voluntary", "involuntary", "migrations", "start_khz", "end_khz")


def require(ok):
    if not ok:
        raise ValueError("Incomplete or inconsistent JSON timing experiment")


def validate(records):
    require(len(records) == len(ORDER) * 9 + 1 and records[-1] == {"complete": True}
            and records[-1]["complete"] is True)
    groups = [[] for _ in ORDER]
    for n, record in enumerate(records[:-1]):
        batch, index = divmod(n, 9)
        arm = ORDER[batch]
        require(record["schema"] == "darcbench.json-timing/1" and record["version"] == "1.2.1"
                and type(record["batch"]) is int and record["batch"] == batch
                and type(record["index"]) is int and record["index"] == index
                and record["arm"] == arm and record["warmup"] is (index < 2)
                and record["operations"] == 2048)
        require(type(record["peak_c"]) in (int, float) and 0 < record["peak_c"] < 85
                and type(record["margin_c"]) in (int, float) and 5 < record["margin_c"] <= 150)
        t = record["timing"]
        require(type(t["wall_ns"]) is int and type(t["window_ns"]) is int
                and 0 < t["wall_ns"] <= t["window_ns"] < 90_000_000_000)
        for key in COUNTERS:
            x = t[key]
            require(x is None or (arm == "B" and type(x) is int and 0 <= x < 2**64))
        if index >= 2:
            groups[batch].append(t)
    return groups


def decompose(rows):
    """Use all observations. Split at the largest supported gap in elapsed time."""
    ordered = sorted(rows, key=lambda t: t["wall_ns"])
    times = [t["wall_ns"] for t in ordered]
    # For fixed work, (higher rate - lower rate) / higher rate.
    def gap(i):
        return (times[i] - times[i - 1]) / times[i]

    split = max(range(2, len(rows) - 1), key=gap)
    missing = {key: sum(t[key] is None for t in rows) for key in COUNTERS}
    invalid = sum(t["thread_cpu_ns"] is not None and
                  not 0 < t["thread_cpu_ns"] <= t["wall_ns"] for t in rows)
    result = dict(missing=missing, invalid_cpu=invalid, gap_fraction=gap(split), contrast=None)
    if gap(split) == 0:
        return result
    fast, slow = ordered[:split], ordered[split:]
    slow_start = times[split]
    labels = [t["wall_ns"] >= slow_start for t in rows]
    result.update(slow_count=sum(labels), switches=sum(a != b for a, b in zip(labels, labels[1:])))
    if missing["thread_cpu_ns"] or invalid:
        return result

    def difference(key):
        return (mean(t[key] for t in slow) - mean(t[key] for t in fast)) / 1e6

    wall = difference("wall_ns")
    cpu = difference("thread_cpu_ns")
    result["contrast"] = dict(wall_ms=wall, thread_cpu_ms=cpu, residual_ms=wall - cpu)
    return result


def analyse(records):
    groups = validate(records)
    batches = []
    for i, rows in enumerate(groups):
        item = dict(batch=i, arm=ORDER[i],
                    median_wall_ms=median(t["wall_ns"] for t in rows) / 1e6,
                    median_window_ms=median(t["window_ns"] for t in rows) / 1e6)
        if ORDER[i] == "B":
            item["diagnostic"] = decompose(rows)
        batches.append(item)
    # Adjacent pairs are AB, BA, BA, AB. Always report B relative to A.
    pairs = []
    for i in range(0, len(batches), 2):
        a, b = sorted(batches[i:i+2], key=lambda row: row["arm"])
        pairs.append({key: b[key] / a[key] - 1 for key in ("median_wall_ms", "median_window_ms")})
    return {"batches": batches, "paired_b_over_a_minus_one": pairs}


def unique(items):
    require(len(dict(items)) == len(items))
    return dict(items)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    args = parser.parse_args()
    try:
        with args.trace.open("rb") as source:
            raw = source.read(1_000_001)
        require(len(raw) <= 1_000_000)
        records = [json.loads(line, object_pairs_hook=unique) for line in raw.splitlines()]
        print(json.dumps(analyse(records), indent=2, allow_nan=False))
    except (ValueError, OSError, TypeError, KeyError, IndexError, RecursionError, ArithmeticError):
        parser.error("Expected one complete unmodified JSON timing trace")
