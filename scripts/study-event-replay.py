#!/usr/bin/env python3
"""Recalculate the paired CLI verification measurements without a private run."""

import argparse
import csv
from math import isfinite
from pathlib import Path
from statistics import median

DATA = Path(__file__).resolve().parents[1] / "docs/experiments/data/event-replay.csv"
ORDER = "ABBABAABBAABABBA"


def read_trials(path):
    trials = {n: [] for n in (2, 32, 128, 256)}
    with path.open(encoding="utf-8", newline="") as source:
        for row in csv.DictReader(source):
            n = int(row["cycles"])
            if n not in trials or int(row["index"]) != len(trials[n]):
                raise ValueError("unexpected cycle count or trial order")
            if int(row["exit"]) or int(row["events"]) != 148 * n + 5:
                raise ValueError("unsuccessful or incomplete verification")
            for key in ["elapsed_ms", "peak_rss_kib", "bundle_bytes", "events_bytes"]:
                value = float(row[key])
                if not isfinite(value) or value <= 0:
                    raise ValueError(f"invalid {key}")
            trials[n].append(row)
    for n, rows in trials.items():
        if "".join(row["arm"] for row in rows) != ORDER:
            raise ValueError(f"expected eight balanced pairs for {n} cycles")
        for key in ["bundle_bytes", "events_bytes"]:
            if len({r[key] for r in rows}) != 1:
                raise ValueError(f"unequal {key} in {n} cycles")
    return trials


def summarize(trials):
    for cycles, rows in trials.items():
        print(f"{cycles} cycles, {rows[0]['events']} events")
        for name, field, scale in [
            ("peak MiB", "peak_rss_kib", 1024),
            ("wall ms", "elapsed_ms", 1),
        ]:
            values = {arm: [] for arm in "AB"}
            changes = []
            for first, second in zip(rows[::2], rows[1::2]):
                for row in (first, second):
                    values[row["arm"]].append(float(row[field]) / scale)
                changes.append(100 * (values["B"][-1] / values["A"][-1] - 1))
            print(f"  {name}   {median(values['A']):.2f} → {median(values['B']):.2f}   "
                  f"{median(changes):+.2f}% [{min(changes):+.2f}, {max(changes):+.2f}]   "
                  f"{sum(x < 0 for x in changes)}/{len(changes)} lower")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", type=Path, nargs="?", default=DATA)
    summarize(read_trials(parser.parse_args().data))
