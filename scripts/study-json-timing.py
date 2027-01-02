#!/usr/bin/env python3
"""Analyse one private, unsigned, fixed-work experiment. No workload or network."""

import argparse
import json
from pathlib import Path
from statistics import mean, median

ORDER = "ABBABAAB"
COUNTERS = ("thread_cpu_ns", "voluntary", "involuntary", "migrations", "start_khz", "end_khz")
LEGACY = "darcbench.json-timing/1"
WITH_RSS = "darcbench.json-timing/2"
CURRENT = "darcbench.json-timing/3"
VERSIONS = {LEGACY: ("1.2.1",), WITH_RSS: ("2.0.0", "3.0.0", "4.0.0"), CURRENT: ("4.0.0",)}
MEMORY = {"rss_start_kib", "rss_end_kib", "minor_faults"}
RSS_LIMIT_KIB = 256 << 10
GROWTH_LIMIT_KIB = 128 << 10


class VersionMismatch(ValueError):
    """Fixed diagnostic safe to display without echoing private trace fields."""


def require(ok):
    if not ok:
        raise ValueError("Incomplete or inconsistent JSON timing experiment")


def validate(records):
    require(len(records) == len(ORDER) * 9 + 1 and records[-1] == {"complete": True}
            and records[-1]["complete"] is True)
    require(type(records[0]) is dict)
    schema = records[0].get("schema")
    version = records[0].get("version")
    if type(schema) is not str or version not in VERSIONS.get(schema, ()):
        raise VersionMismatch("Unsupported JSON timing schema or CPU workload version")
    fields = {"schema", "version", "batch", "index", "arm", "warmup", "operations",
              "peak_c", "margin_c", "timing"}
    timing_fields = {"wall_ns", "window_ns", *COUNTERS}
    if schema == CURRENT:
        timing_fields.update(("raw_ns", "outer_ns"))
    if schema != LEGACY:
        fields.update(MEMORY)
        initial_rss = records[0].get("rss_start_kib")
    groups = [[] for _ in ORDER]
    for n, record in enumerate(records[:-1]):
        batch, index = divmod(n, 9)
        arm = ORDER[batch]
        require(type(record) is dict and set(record) == fields)
        if record["schema"] != schema or record["version"] != version:
            raise VersionMismatch("JSON timing records must all use one schema and CPU workload version")
        require(type(record["batch"]) is int and record["batch"] == batch
                and type(record["index"]) is int and record["index"] == index
                and record["arm"] == arm and record["warmup"] is (index < 2)
                and type(record["operations"]) is int and record["operations"] == 2048)
        require(type(record["peak_c"]) in (int, float) and 0 < record["peak_c"] < 85
                and type(record["margin_c"]) in (int, float) and 5 < record["margin_c"] <= 150)
        t = record["timing"]
        require(type(t) is dict and set(t) == timing_fields
                and type(t["wall_ns"]) is int and type(t["window_ns"]) is int
                and 0 < t["wall_ns"] <= t["window_ns"] < 90_000_000_000)
        if schema == CURRENT:
            raw, outer = t["raw_ns"], t["outer_ns"]
            if arm == "A":
                require(outer is None and raw is None)
            else:
                require(type(outer) is int and t["wall_ns"] <= outer <= t["window_ns"])
                # Distinct clock domains. A raw reading may lie on either
                # side of both monotonic durations even with correct nesting.
                require(raw is None or (type(raw) is int and 0 < raw < 90_000_000_000))
        for key in COUNTERS:
            x = t[key]
            require(x is None or (arm == "B" and type(x) is int and 0 <= x < 2**64))
        if schema != LEGACY:
            for key in ("rss_start_kib", "rss_end_kib"):
                rss = record[key]
                require(type(rss) is int and 0 < rss < RSS_LIMIT_KIB
                        and rss - initial_rss < GROWTH_LIMIT_KIB)
            faults = record["minor_faults"]
            require(faults is None or (type(faults) is int and 0 <= faults < 2**64))
        if index >= 2:
            groups[batch].append(record)
    return groups


def memory_summary(rows):
    missing = sum(row["minor_faults"] is None for row in rows)
    # Suppress the entire rate when any measured delta was unavailable or reset.
    rate = None if missing else (sum(row["minor_faults"] for row in rows)
                                 / sum(row["operations"] for row in rows))
    return dict(missing_minor_faults=missing, minor_faults_per_operation=rate,
                rss_change_kib=rows[-1]["rss_end_kib"] - rows[0]["rss_start_kib"],
                max_sampled_rss_kib=max(max(r["rss_start_kib"], r["rss_end_kib"]) for r in rows))


def clock_excess(rows):
    """Describe positive overruns without clamping a timer or inferring a cause."""
    observed = [t for t in rows if t["thread_cpu_ns"] is not None]
    over = [t for t in observed if t["thread_cpu_ns"] > t["wall_ns"]]
    excess = [t["thread_cpu_ns"] - t["wall_ns"] for t in over]
    return dict(observed=len(observed),
                zero=sum(t["thread_cpu_ns"] == 0 for t in observed),
                above_wall=len(over),
                above_window=sum(t["thread_cpu_ns"] > t["window_ns"] for t in over),
                median_excess_ns=median(excess) if excess else None,
                max_excess_ns=max(excess, default=None),
                max_excess_ppm=max((delta * 1_000_000 / t["wall_ns"]
                                    for delta, t in zip(excess, over)), default=None))


def clock_bracket(rows):
    """Count cross-clock disagreements. Never use a wider window to restore a contrast."""
    raw = [t for t in rows if t["raw_ns"] is not None]
    cpu = [t for t in rows if t["thread_cpu_ns"]]
    paired = [t for t in cpu if t["raw_ns"] is not None]

    def relative(key):
        if not raw:
            return None
        return median((t[key] - t["raw_ns"]) * 1_000_000 / t["raw_ns"] for t in raw)

    return dict(raw_readings=len(raw), positive_cpu=len(cpu), paired=len(paired),
                cpu_above_outer=sum(t["thread_cpu_ns"] > t["outer_ns"] for t in cpu),
                cpu_above_raw=sum(t["thread_cpu_ns"] > t["raw_ns"] for t in paired),
                cpu_above_wall_within_raw=sum(t["wall_ns"] < t["thread_cpu_ns"] <= t["raw_ns"]
                                              for t in paired),
                raw_above_outer=sum(t["raw_ns"] > t["outer_ns"] for t in raw),
                raw_below_wall=sum(t["raw_ns"] < t["wall_ns"] for t in raw),
                median_wall_vs_raw_ppm=relative("wall_ns"),
                median_outer_vs_raw_ppm=relative("outer_ns"))


def decompose(rows):
    """Use all observations. Split at the largest supported gap in elapsed time."""
    ordered = sorted(rows, key=lambda t: t["wall_ns"])
    times = [t["wall_ns"] for t in ordered]
    # For fixed work, (higher rate - lower rate) / higher rate.
    def gap(i):
        return (times[i] - times[i - 1]) / times[i]

    split = max(range(2, len(rows) - 1), key=gap)
    missing = {key: sum(t[key] is None for t in rows) for key in COUNTERS}
    timing = clock_excess(rows)
    invalid = timing["zero"] + timing["above_wall"]
    result = dict(missing=missing, invalid_cpu=invalid, clock_excess=timing,
                  gap_fraction=gap(split), contrast=None)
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
    schema = records[0]["schema"]
    batches = []
    for i, measured in enumerate(groups):
        rows = [record["timing"] for record in measured]
        item = dict(batch=i, arm=ORDER[i],
                    median_wall_ms=median(t["wall_ns"] for t in rows) / 1e6,
                    median_window_ms=median(t["window_ns"] for t in rows) / 1e6)
        if ORDER[i] == "B":
            item["diagnostic"] = decompose(rows)
            if schema == CURRENT:
                item["diagnostic"]["clock_bracket"] = clock_bracket(rows)
        if schema != LEGACY:
            item["memory"] = memory_summary(measured)
        batches.append(item)
    # Adjacent pairs are AB, BA, BA, AB. Always report B relative to A.
    pairs = []
    for i in range(0, len(batches), 2):
        a, b = sorted(batches[i:i+2], key=lambda row: row["arm"])
        pairs.append({key: b[key] / a[key] - 1 for key in ("median_wall_ms", "median_window_ms")})
    return dict(schema=schema, version=records[0]["version"], batches=batches,
                paired_b_over_a_minus_one=pairs)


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
    except VersionMismatch as exc:
        parser.error(str(exc))
    except (ValueError, OSError, TypeError, KeyError, IndexError, RecursionError, ArithmeticError):
        parser.error("Expected one complete unmodified JSON timing trace")
