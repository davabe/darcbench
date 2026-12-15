#!/usr/bin/env python3
"""Recompute the paired pgbench pilot. No database or client is invoked."""

import csv
import math
import statistics
from pathlib import Path

DATA = Path(__file__).resolve().parents[1] / "docs/experiments/data/pgbench-tails.csv"


def pairs():
    with DATA.open(encoding="utf-8", newline="") as stream:
        rows = list(csv.DictReader(stream))
    indexed = {(int(r["block"]), int(r["trial"]), r["shape"]): r for r in rows}
    if len(indexed) != 32 or len(indexed) != len(rows):
        raise ValueError("Expected 32 distinct phases across two complete blocks")
    for block, order in enumerate(("ABBABAAB", "BAABABBA"), start=1):
        for index in range(0, 8, 2):
            for shape in ("read", "write"):
                pair = {}
                for trial in (index, index + 1):
                    row = indexed[block, trial, shape]
                    if row["arm"] != order[trial] or int(row["seed"]) != 971113 + index // 2:
                        raise ValueError("Order or paired seed mismatch")
                    fields = ("log_bytes", "p50_us", "p95_us", "p99_us")
                    if any(bool(row[k]) != (row["arm"] == "B") for k in fields):
                        raise ValueError("Only arm B recorded transactions")
                    if row["arm"] == "B" and not (
                        0 < int(row["p50_us"]) <= int(row["p95_us"]) <= int(row["p99_us"])
                    ):
                        raise ValueError("Impossible rank order")
                    pair[row["arm"]] = row
                yield shape, pair["A"], pair["B"]


def change(actual, reference):
    return 100 * (actual / reference - 1)


def summary(name, values):
    if len(values) != 8 or not all(map(math.isfinite, values)):
        raise ValueError("Expected eight finite observations")
    print(f"{name:31} {min(values):9.3f} {statistics.median(values):9.3f} {max(values):9.3f}")


def main():
    observations = list(pairs())
    for shape in ("read", "write"):
        records = [(a, b) for kind, a, b in observations if kind == shape]
        total = sum(int(b["transactions"]) for _, b in records)
        late = [sum(float(pair[i]["lag_ms"]) > 5 for pair in records) for i in (0, 1)]
        print(f"{shape}, {total} logged, mean lag > 5 ms in A {late[0]}/8 and B {late[1]}/8")
        print(f"{'field':31} {'min':>9} {'median':>9} {'max':>9}")
        errors = []
        for _, b in records:
            estimate = float(b["mean_ms"]) + 1.645 * float(b["stddev_ms"])
            errors.append(change(estimate, int(b["p95_us"]) / 1000))
        summary("estimated vs observed p95 (%)", errors)
        summary("observed p95 (ms)", [int(b["p95_us"]) / 1000 for _, b in records])
        for field in ("tps", "mean_ms", "lag_ms"):
            summary(f"paired B vs A {field} (%)", [
                change(float(b[field]), float(a[field])) for a, b in records
            ])
        summary("log bytes", [int(b["log_bytes"]) for _, b in records])


if __name__ == "__main__":
    main()
