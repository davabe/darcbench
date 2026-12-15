#!/usr/bin/env python3
"""Check the offline Quick gather study. Python 3.10+ standard library.

Input is a local directory of per-child requests, resource counters and
unmodified stdout/stderr. The raw observations are private. See the memory
observer experiment for the schedule and schema. No workload runs here.
"""

import argparse
import csv
import json
import math
from pathlib import Path
from statistics import median

SINGLE = "random_read.single"
MULTI = "random_read.multi"
SEED = "982568536417328877"
FLOORS = "abdcbcadcdbadacb" * 2 + "xyyxyxxyyxxyxyyx"
FIXED = "0110100110010110"
TRIPLETS = "abcbcacabcbabacacb"
BOOTS = {
    "1": (0, FLOORS[:21]),
    "rest": (21, FLOORS[21:]),
    "fixed-a": (0, FIXED),
    "fixed-b": (0, FIXED.translate(str.maketrans("01", "10"))),
    "triplet-a": (0, TRIPLETS),
    "triplet-b": (0, TRIPLETS[::-1]),
    "observer-a": (0, TRIPLETS),
    "observer-b": (0, TRIPLETS[::-1]),
    "trace": (0, "abbabaab" + "ab"),
}


def relative_mad(values):
    center = median(values)
    return 148.26 * median(abs(x - center) for x in values) / center


def settings(boot, i, arm):
    if boot in ("1", "rest"):
        mask = [0] if arm in "cd" else [0, 1]
        floor = 2 if arm in "bdy" else 1
        return mask, floor, MULTI if arm in "xy" else SINGLE, 32 if arm in "xy" else 64
    if boot == "trace":
        return [0], 4 if i < 4 else 1, SINGLE if i < 8 else "triad.multi", (64, 4, 256)[i // 4]
    if boot.startswith("fixed"):
        mask = [int(arm)]
    elif boot.startswith("observer"):
        mask = [int(boot.endswith("b"))]
    else:
        mask = {"a": [0, 1], "b": [0], "c": [1]}[arm]
    return mask, 1, SINGLE, 64


def trial(path, boot, i, arm):
    def check(condition, field):
        if not condition:
            raise ValueError(f"{path} inconsistent {field}")

    mask, floor, metric, size = settings(boot, i, arm)
    request = json.loads((path / "request.json").read_text())
    stats = json.loads((path / "resources.json").read_text())
    check(request == {"mask": mask, "passes": floor, "metric": metric}, "request")
    check((stats["arm"], stats["index"], stats["mask"]) == (arm, i, mask), "resources")
    check(set(stats["cpus"]).issubset(mask), "observed CPUs")
    if boot.startswith("observer") or boot == "trace":
        same = arm == "a" and boot != "trace"
        check(stats["observer"] == (mask if same else [1 - mask[0]]), "observer CPU")
        check((stats["polls"] == 0) == (boot == "trace" or arm == "c"), "polls")

    with (path / "samples.csv").open(newline="") as stream:
        rows = list(csv.DictReader(stream))
    stderr = (path / "stderr.txt").read_text()
    failed = stats["code"] != 0
    check(len(stderr.splitlines()) == 1 and len(rows) == (0 if failed else 6), "streams")
    check(stats["code"] in (0, 1), "exit status")
    precondition = boot == "trace" and i >= 8
    check(not precondition or failed, "budget guard")
    if failed:
        cause = "above the" if precondition else "memory diagnostic time limit exceeded"
        check(cause in stderr, "stop reason")
        if not (boot == "trace" and arm == "b"):
            print(f"{boot}/{path.name} failed before structured reporting, wall={stats['wall']:.3f}s")
            return None

    meta = json.loads(stderr)
    check(meta["label"] == path.name and meta["pass"] == 1 and meta["profile"] == "quick", "pass")
    check(meta["module"] == "memory.bandwidth" and meta["module_version"] == "3.1.1", "workload")
    check((meta.get("status") == "failed") == failed, "failure state")
    ctx = meta["context"]
    d = ctx["diagnostic"]
    workers = 1 if metric == SINGLE else 2
    check(d["metric"] == metric and d["min_passes"] == floor, "metric or pass floor")
    check(d["working_set_bytes_per_worker"] == size << 20 and d["threads"] == workers, "shape")
    check(d["time_limit_s"] == 60 and not d["persistent_workers"], "limits")
    check(ctx.get("seed", SEED) == d.get("seed", SEED) == SEED and
          ("seed" in ctx or "seed" in d), "seed")
    if precondition:
        check("probes" not in d and "completed_samples" not in d, "invented work")
        print(f"{boot}/{path.name} refused before allocation")
        return None
    probes = d["probes"]
    check(d["target_rep_ms"] == 200 and all(p["passes"] >= 1 and
          math.isfinite(p["duration_ms"]) and p["duration_ms"] > 0 for p in probes), "probes")
    if failed:
        rows = d["completed_samples"]
        check(len(rows) <= 6, "partial count")
    else:
        other = ctx["calibration_probes"][metric]
        check([(p["passes"], p["duration_ms"]) for p in probes] ==
              [(p["iterations"], ms) for p in other for ms in p["elapsed_ms"]], "probe replay")
        check(all(r["label"] == path.name and r["metric"] == metric and r["unit"] == "MiB/s"
                  for r in rows), "CSV")
    passes = d["effective_passes"]
    if rows:
        check(passes == max(floor, d["calibrated_passes"]), "work count")
    for j, row in enumerate(rows):
        check(str(row["warmup"]).lower() == ("true" if j == 0 else "false") and
              int(row["rep"]) == max(0, j - 1), "phase numbering")
        rate, ms = float(row["value"]), float(row["duration_ms"])
        check(rate > 0 and ms > 0 and math.isclose(rate * ms, 1000 * size * passes * workers,
              rel_tol=1e-12), "rate")
    if boot == "trace":
        print(f"{boot}/{path.name} exit={stats['code']} probes={len(probes)} "
              f"retained={len(rows)} wall={stats['wall']:.3f}s rss={stats['maxrss_kib']} KiB")
    if failed:
        return None
    rates = [float(r["value"]) for r in rows[1:]]
    return dict(stats, rate=median(rates), mad=relative_mad(rates), passes=passes,
                drift=float(rows[-1]["duration_ms"]) / float(rows[1]["duration_ms"]))

def span(values):
    return f"{median(values):.4f} [{min(values):.4f}, {max(values):.4f}]"


def describe(boot, sequence, trials):
    for arm in sorted(set(sequence)):
        good = [r for r, a in zip(trials, sequence) if a == arm and r]
        if not good:
            print(f"{boot}/{arm} no completed trials")
            continue
        rates = [r["rate"] for r in good]
        changes = [abs(r["drift"] - 1) * 100 for r in good]
        across = f"{relative_mad(rates):.3f}%" if len(rates) >= 3 else "n/a"
        slow = [r for r in good if r["rate"] < 50]
        print(f"{boot}/{arm} completed={len(good)}/{sequence.count(arm)} "
              f"MiB/s={span(rates)} below50={len(slow)} "
              f"slow_no_observed_migration={sum(r['migrations'] == 0 for r in slow)} "
              f"MAD_within={median(r['mad'] for r in good):.3f}% across={across} "
              f"wall={median(r['wall'] for r in good):.3f}s "
              f"cpu={median(r['user'] + r['sys'] for r in good):.3f}s "
              f"switches={median(r['switches'] for r in good)} "
              f"passes={sorted({r['passes'] for r in good})} "
              f"absolute_drift={median(changes):.3f}% "
              f"over_2x={sum(r['drift'] > 2 or r['drift'] < 0.5 for r in good)}")
    if boot.startswith("fixed"):
        pairs, step = ["10"], 2
    elif boot.startswith("triplet"):
        pairs, step = ["ab", "ac", "cb"], 3
    elif boot.startswith("observer"):
        pairs, step = ["ab", "ac", "bc"], 3
    elif boot == "rest":
        trials = [r for r, a in zip(trials, sequence) if a in "xy"]
        pairs, step = ["yx"], 2
    else:
        return
    groups = [{r["arm"]: r for r in trials[i:i + step] if r}
              for i in range(0, len(trials), step)]
    for a, b in pairs:
        ratios = [g[a]["rate"] / g[b]["rate"] for g in groups if a in g and b in g]
        result = span(ratios) if ratios else "n/a"
        print(f"{boot} {a}/{b} {len(ratios)}/{len(groups)} {result}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    for boot, (start, order) in BOOTS.items():
        folder = args.root / boot
        entries = [(i, arm, folder / f"g{i:02}{arm}") for i, arm in enumerate(order, start)]
        if {p for _, _, p in entries} != set(folder.glob("g*")):
            raise ValueError(f"{boot} missing or extra trials")
        trials = [trial(p, boot, i, arm) for i, arm, p in entries]
        if boot != "trace":
            describe(boot, order, trials)


if __name__ == "__main__":
    main()
