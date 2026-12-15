#!/usr/bin/env python3
"""Recompute the paired descriptive statistics in the Endurance memory study.

This only reads a CSV of resource use. No guest, benchmark, key or bundle is
required to audit the summary. Each block contributes one comparison per pair.
"""

import argparse
import csv
import itertools
import math
from pathlib import Path
from statistics import median

DATA = Path(__file__).resolve().parents[1] / "docs/experiments/data/endurance-replay.csv"
MEASURES = {
    "peak MiB": lambda r: float(r["final_peak_kib"]) / 1024,
    "replay ms": lambda r: float(r["replay_ms"]),
    "close ms": lambda r: float(r["final_ms"]),
    "combined ms": lambda r: float(r["replay_ms"]) + float(r["final_ms"]),
}


def read_blocks(path):
    blocks = {}
    with path.open(encoding="utf-8", newline="") as source:
        for row in csv.DictReader(source):
            key = (row["mode"], row["pair"])
            arm = row["arm"]
            order = row["order"]
            block = blocks.setdefault(key, {})
            if arm in block or sorted(order) != list("ABC"):
                raise ValueError(f"duplicate arm or invalid order in {key}")
            if int(row["position"]) != order.index(arm):
                raise ValueError(f"inconsistent position in {key}")
            if not all(math.isfinite(f(row)) and f(row) > 0 for f in MEASURES.values()):
                raise ValueError(f"invalid timing or memory measurement in {key}")
            block[arm] = row
    if not blocks:
        raise ValueError("no observations")
    for key, block in blocks.items():
        if sorted(block) != list("ABC"):
            raise ValueError(f"incomplete block {key}")
        for field in ["order", "cycles", "events"]:
            if len({r[field] for r in block.values()}) != 1:
                raise ValueError(f"unequal {field} in {key}")
    return blocks


def summarize(blocks):
    for mode in sorted({key[0] for key in blocks}):
        pairs = [v for k, v in blocks.items() if k[0] == mode]
        orders = sorted(p["A"]["order"] for p in pairs)
        if orders != ["".join(p) for p in itertools.permutations("ABC")]:
            raise ValueError(f"{mode} requires one block per permutation")
        if len({p["A"]["cycles"] for p in pairs}) != 1:
            raise ValueError(f"cycle count varied in {mode}")
        print(f"{mode} · {pairs[0]['A']['cycles']} passes · {len(pairs)} blocks")
        for label, measure in MEASURES.items():
            values = {arm: [measure(p[arm]) for p in pairs] for arm in "ABC"}
            estimates = "  ".join(f"{arm} {median(v):.2f}" for arm, v in values.items())
            print(f"  {label:<12} {estimates}")
            for a, b in ("AB", "BC", "AC"):
                changes = [100 * (y / x - 1) for x, y in zip(values[a], values[b])]
                print(f"    {a} → {b}  {median(changes):+.2f}%  "
                      f"[{min(changes):+.2f}%, {max(changes):+.2f}%]")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", nargs="?", type=Path, default=DATA)
    summarize(read_blocks(parser.parse_args().data))


if __name__ == "__main__":
    main()
