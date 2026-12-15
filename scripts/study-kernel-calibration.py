#!/usr/bin/env python3
"""Sensitivity of CPU and memory batch sizing, Python 3.10+ stdlib.

Supply the optional local directory of verified guest files to repeat the
paired analysis. Use darcbench verify with each original event log first.
This script computes descriptive statistics and does not authenticate data.
"""

import argparse
import json
import math
from pathlib import Path
from random import Random
import runpy
from statistics import mean, median, quantiles, stdev

ROOT = Path(__file__).resolve().parents[1]
SCHEDULE = (("quick", "abbabaabbaababba"), ("standard", "abbabaab"))
REPLICATION = (("quick", "baababbaabbabaab"), ("standard", "baababbaabbabaababbabaabbaababba"))
BOOTSTRAP_DRAWS = 4096
TARGET = {"quick": 200, "standard": 300, "deep": 500}
VERSION = {"a": ["1.1.2", "3.0.1"], "b": ["1.2.0", "3.1.0"]}
KERNELS = {"cpu.mixed": "iterations", "memory.bandwidth": "passes"}
TRIALS = 10_000


def check(condition, msg):
    if not condition:
        raise ValueError(msg)


def sensitivity():
    # Use the existing independent search model. The kernel experiment
    # changes the cost distribution and the placement of the first pause.
    search = runpy.run_path(str(ROOT / "scripts/study-runtime-calibration.py"))["search"]
    for cold in (34.9, 35.0):
        trace = [(10, 5, cold)] + [(10, 5, 0)] * 74
        for method in ("single", "confirm"):
            n, k, elapsed = search(method, trace)
            print(f"cliff first={15+cold:.1f} method={method} n={n} "
                  f"probes={k} calibration_ms={elapsed:g} rate={1000*n/(10+5*n):.3f}")
    for scenario in ("clean", "cold", "isolated", "persistent", "correlated"):
        rng = Random(20261215)
        waits = Random(20261216)
        rows = []
        for _ in range(TRIALS):
            setup, cost = rng.uniform(0, 10), 10 ** rng.uniform(-2, 1.5)
            if scenario == "correlated":
                # Start in stationarity. Carry the previous state with
                # probability 0.9 and otherwise redraw a 5% stall flag.
                slow = waits.random() < 0.05
                trace = []
                for _ in range(75):
                    trace.append((setup, cost, 1000 if slow else 0))
                    if waits.random() >= 0.9:
                        slow = waits.random() < 0.05
            else:
                pauses = {"clean": 0, "cold": 1, "isolated": 1, "persistent": 3}[scenario]
                delay = 35 if scenario == "cold" else 1000
                trace = [(setup, cost, delay if i < pauses else 0) for i in range(75)]
            pair = []
            for method in ("single", "confirm"):
                n, _, probe_ms = search(method, trace)
                ordinary = setup + n * cost
                pair.append((int(ordinary < 20), abs(math.log2(ordinary/200)), probe_ms))
            rows.append(pair)
        changes = [(b[0]-a[0])*100 for a, b in rows]
        se = stdev(changes) / math.sqrt(TRIALS)
        mean_delta = mean(changes)
        for arm in (0, 1):
            short, errors, ms = zip(*(r[arm] for r in rows))
            print(f"simulation {scenario} arm={'ab'[arm]} trials={TRIALS} "
                  f"short={sum(short)} med_abs_log2={median(errors):.5f} "
                  f"avg_probe_ms={mean(ms):.1f}")
        print(f"change_pp={mean_delta:+.2f} paired_mc_se_pp={se:.3f}")


def relative_mad(values):
    middle = median(values)
    check(middle > 0, "relative MAD needs a positive median")
    return median(abs(x - middle) for x in values) / middle


def read(path, arm=None, expected=None, seen=None):
    bundle = json.loads(path.read_text(encoding="utf-8"))
    run = bundle["run"]
    profile = run.get("workload_profile", run["profile"])
    if seen is not None:
        check(run["run_id"] not in seen, f"repeated run in {path}")
        seen.add(run["run_id"])
    check(run["state"] == "completed" and profile in TARGET, f"unexpected plan or state in {path}")
    if arm is not None:
        check(profile == expected, f"unexpected profile in {path}")
        check([m["module"]["id"] for m in bundle["modules"]] == list(KERNELS)
              and all(m["status"] in {"completed", "degraded"} for m in bundle["modules"]),
              f"unexpected workload in {path}")
        check([m["module"]["version"] for m in bundle["modules"]] == VERSION[arm],
              f"unexpected module versions in {path}")
    data = {}
    for m in bundle["modules"]:
        kind = m["module"]["id"]
        if kind not in KERNELS:
            continue
        ctx = m["context"]
        target = TARGET[profile]
        check(ctx.get("target_rep_ms", target) == target, f"unexpected target in {path}")
        for metric in m["metrics"]:
            key = metric["key"]
            ident = (kind, key)
            samples = [s for s in metric["samples"] if not s["warmup"]]
            times = [s["duration_ms"] for s in samples]
            values = [s["value"] for s in samples]
            if arm is not None:
                check(len(times) in ({"quick": (5,), "standard": (7, 14)}[profile]),
                      f"unexpected sample count in {path}")
            check(all(math.isfinite(x) and x > 0 for x in [metric["value"], *values]),
                  f"unusable value in {path}")
            check(ident not in data and times and all(math.isfinite(t) and t > 0 for t in times),
                  f"missing timers, nonpositive observations or duplicate in {path}")
            ratio = median(times)/target
            steps = ctx.get("calibration_probes", {}).get(key, [])
            check(bool(steps) == (arm == "b"), f"unexpected trace in {path}")
            batch = ctx["calibration"][f"{key}.{KERNELS[kind]}"]
            data[ident] = dict(ratio=ratio, error=abs(math.log2(ratio)), floor=sum(t < 20 for t in times),
                               count=len(times), batch=batch, value=metric["value"],
                               within=relative_mad(values), degraded=m["status"] == "degraded",
                               timers=sum(len(s["elapsed_ms"]) for s in steps),
                               disputed=sum(len(s["elapsed_ms"]) == 3 for s in steps),
                               probe_ms=sum(sum(s["elapsed_ms"]) for s in steps))
    check(len(data) == 23, f"incomplete CPU and memory record in {path}")
    return data


def describe(label, runs):
    for kind in KERNELS:
        items = [v for run in runs for (module, _), v in run.items() if kind == module]
        ratios = [v["ratio"] for v in items]
        print(f"{label} {kind} series={len(items)} below={sum(x < .5 for x in ratios)} "
              f"above={sum(x > 2 for x in ratios)} under20={sum(v['floor'] for v in items)} "
              f"samples={sum(v['count'] for v in items)} batch1={sum(v['batch']==1 for v in items)} "
              f"ratio_range=[{min(ratios):.4f},{max(ratios):.4f}] "
              f"median_error={median(v['error'] for v in items):.5f}")


def dispersion(profile, kind, blocks):
    keys = sorted(k for k in blocks[0]["a"][0] if k[0] == kind)
    n = len(blocks)
    rows = {arm: [[p[arm][0][k] for p in blocks] for k in keys] for arm in "ab"}
    series = {arm: [[r["value"] for r in runs] for runs in rows[arm]] for arm in "ab"}

    def summarize(arm, indices):
        return 100 * median(relative_mad([x[j] for j in indices]) for x in series[arm])

    def difference(indices):
        return summarize("b", indices) - summarize("a", indices)

    # Draw adjacent pairs with replacement. Both arms and all keys use
    # identical indices, preserving dependence within each sampled pair.
    rng = Random(20261215)
    draws = [difference([rng.randrange(n) for _ in range(n)]) for _ in range(BOOTSTRAP_DRAWS)]
    q = quantiles(draws, n=40, method="inclusive")
    leave_one_out = [difference([j for j in range(n) if j != i]) for i in range(n)]
    print(f"{profile} {kind} pairs={n} mad_a_pct={summarize('a', range(n)):.5f} "
          f"mad_b_pct={summarize('b', range(n)):.5f} delta_pp={difference(range(n)):+.5f} "
          f"bootstrap_pp=[{q[0]:+.5f},{q[-1]:+.5f}] "
          f"leave_one_out_pp=[{min(leave_one_out):+.5f},{max(leave_one_out):+.5f}]")
    shifts = []
    for i, (_, key) in enumerate(keys):
        a, b = series["a"][i], series["b"][i]
        shift = median(100 * (y/x - 1) for x, y in zip(a, b, strict=True))
        shifts.append(shift)
        batches = [median(r["batch"] for r in rows[arm][i]) for arm in "ab"]
        print(f"{profile} {key} mad_pct=[{100*relative_mad(a):.4f},{100*relative_mad(b):.4f}] "
              f"rate_shift_pct={shift:+.4f} batches={batches}")
    print(f"{profile} {kind} median_key_shift_pct={median(shifts):+.4f} "
          f"key_range=[{min(shifts):+.4f},{max(shifts):+.4f}]")


def paired(root, schedule, seen):
    index = 0
    for profile, order in schedule:
        blocks = []
        for first in range(0, len(order), 2):
            block = {}
            for arm in order[first:first+2]:
                folder = root / f"cal-{index:02}-{profile}-{arm}"
                data = read(folder / "bundle.json", arm, profile, seen)
                usage = json.loads((folder / "resources.json").read_text(encoding="utf-8"))
                check(usage["code"] == 0 and usage["status"] == "completed", f"failed run in {folder}")
                block[arm] = (data, usage)
                index += 1
            check(block.keys() == {"a", "b"}, "each pair must have both arms")
            blocks.append(block)
        identifiers = set(blocks[0]["a"][0])
        for arm in "ab":
            runs = [p[arm][0] for p in blocks]
            check(all(r.keys() == identifiers for r in runs), "unmatched metric sets")
            describe(f"{profile}-{arm}", runs)
            resources = [p[arm][1] for p in blocks]
            print(f"{profile}-{arm} wall={median(r['wall'] for r in resources):.2f} "
                  f"rss_kib={median(r['maxrss_kib'] for r in resources):.0f} "
                  f"cpu_s={median(r['user']+r['sys'] for r in resources):.2f}")
            for kind in KERNELS:
                keys = sorted(k for k in identifiers if k[0] == kind)
                records = [r[k] for r in runs for k in keys]
                print(f"{profile}-{arm} {kind} within_mad_pct={100*median(v['within'] for v in records):.5f} "
                      f"extensions={sum(v['count'] == 14 for v in records)} "
                      f"degraded_runs={sum(r[keys[0]]['degraded'] for r in runs)}")
            if arm == "b":
                records = [v for r in runs for v in r.values()]
                print(f"timers={sum(v['timers'] for v in records)} "
                      f"disputed={sum(v['disputed'] for v in records)} "
                      f"median_probe_s={median(sum(v['probe_ms'] for v in r.values()) for r in runs)/1e3:.2f}")

        def report(measure, values):
            print(f"{profile} {measure} pairs={len(values)} median={median(values):+.5f} "
                  f"range=[{min(values):+.5f},{max(values):+.5f}]")

        report("wall_delta_pct", [(p["b"][1]["wall"]/p["a"][1]["wall"]-1)*100 for p in blocks])
        for kind in KERNELS:
            dispersion(profile, kind, blocks)
        for kind in [*KERNELS, "all"]:
            keys = [k for k in identifiers if kind == "all" or k[0] == kind]
            report(f"{kind}_error_delta", [
                median(p["b"][0][key]["error"] - p["a"][0][key]["error"] for key in keys)
                for p in blocks])
    check(len(list(root.glob("*/bundle.json"))) == index, "unexpected additional observations")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pilot", type=Path, help="directory of the six verified unpaired guest runs")
    parser.add_argument("--paired", type=Path, help="directory of all 24 verified paired guest runs")
    parser.add_argument("--replication", type=Path, help="directory of all 48 replication runs")
    args = parser.parse_args()
    sensitivity()
    files = sorted((ROOT / "corpus/2026-08").glob("*.json"))
    check(len(files) == 6, "expected all six historical runs")
    describe("corpus", [read(path) for path in files])
    seen = set()
    if args.pilot:
        for profile, ids in (("quick", range(4)), ("standard", range(4, 6))):
            describe(f"pilot-{profile}", [
                read(args.pilot / f"cal-{i:02}-{profile}-a/bundle.json", "a", profile, seen) for i in ids])
    if args.paired:
        print("Original pairs")
        paired(args.paired, SCHEDULE, seen)
    if args.replication:
        print("Replication")
        paired(args.replication, REPLICATION, seen)


if __name__ == "__main__":
    main()
