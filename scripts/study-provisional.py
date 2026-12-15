#!/usr/bin/env python3
"""Reproduce the provisional score experiment on synthetic Endurance inputs."""

import argparse
import csv
from hashlib import sha256
from pathlib import Path
import statistics
import subprocess
import sys


CYCLES = (2, 32, 128, 256)
ORDER = "ABBABAABBAABABBA"
MODES = {"A": "full", "B": "incremental"}
HEADER = ("cycles", "trial", "arm", "events", "elapsed_ns")
DATA = Path(__file__).resolve().parents[1] / "docs/experiments/data/provisional.csv"


def measure(binary, fixtures):
    command = str(binary.resolve(strict=True))
    print("binary", sha256(binary.read_bytes()).hexdigest(), file=sys.stderr)
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(HEADER)
    for cycles in CYCLES:
        path = fixtures / f"fixtures-{cycles}" / "bundle.json"
        reference = None
        print(cycles, "input", sha256(path.read_bytes()).hexdigest(), file=sys.stderr)
        for index, arm in enumerate("AB" + ORDER, start=-2):
            result = subprocess.run([command, path, MODES[arm]], capture_output=True,
                                    timeout=85, check=True)
            events, elapsed = map(int, result.stderr.split())
            if events != 2 * cycles or elapsed <= 0:
                raise ValueError("missing projections or invalid duration")
            if reference is None:
                reference = result.stdout
                print(cycles, "projection", sha256(reference).hexdigest(), file=sys.stderr)
            if reference != result.stdout:
                raise ValueError(f"unequal scores at {cycles} cycles, trial {index}")
            if index < 0:
                print(cycles, "warm-up", arm, elapsed, file=sys.stderr)
            else:
                writer.writerow((cycles, index, arm, events, elapsed))


def summarize(path):
    with path.open(encoding="utf-8", newline="") as file:
        rows = csv.reader(file)
        if tuple(next(rows)) != HEADER:
            raise ValueError("unexpected CSV fields")
        for cycles in CYCLES:
            times = {"A": [], "B": []}
            changes = []
            for index, arm in enumerate(ORDER):
                n, trial, label, events, elapsed = next(rows)
                if (int(n), int(trial), label, int(events)) != (cycles, index, arm, 2 * cycles):
                    raise ValueError("unexpected trial or projection count")
                if int(elapsed) <= 0:
                    raise ValueError("invalid duration")
                times[arm].append(int(elapsed) / 1e6)
                if index % 2:
                    changes.append(100 * (times["B"][-1] / times["A"][-1] - 1))
            a, b = (statistics.median(times[key]) for key in "AB")
            print(f"{cycles:3} cycles  {a:.3f} → {b:.3f} ms  {statistics.median(changes):+.2f}% "
                  f"[{min(changes):+.2f}, {max(changes):+.2f}]  "
                  f"{sum(c < 0 for c in changes)}/8 lower")
        if next(rows, None) is not None:
            raise ValueError("unexpected extra trial")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--measure", nargs=2, type=Path, metavar=("EXAMPLE_BINARY", "FIXTURES_DIR"))
    parser.add_argument("--csv", type=Path, default=DATA)
    args = parser.parse_args()
    if args.measure:
        measure(*args.measure)
    else:
        summarize(args.csv)
