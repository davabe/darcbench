#!/usr/bin/env python3
"""Compare two one-look sampling rules offline. Python 3.10+ standard library."""

import argparse
import csv
import json
import runpy
from functools import cache
from math import comb, exp, isfinite, log, sqrt
from pathlib import Path
from random import Random
from statistics import NormalDist, median

# Import the existing study's functions only. Its corpus and optional Rust
# checks live behind __main__, so neither executes here.
study = runpy.run_path(str(Path(__file__).with_name("study-sampling.py")))
check, close = study["check"], study["close"]
summary, unstable, bound = study["summary"], study["unstable"], study["BOUND"]
ORIGINAL = ("IID", "AR", "Drift", "Mixture")
SCENARIOS = ORIGINAL + ("Tail down", "Tail up", "Step down", "Step up",
                        "Start high", "Start low")
TAIL_WEIGHT = 0.05
SWITCH = 0.15


def switches(values):
    """Match reliability.rs on contiguous positive observations in time order."""
    n = len(values)
    if n < 5:
        return 0
    ranks = sorted(values)
    support = max(2, (n + 3) // 4)
    for split in range(support, n - support + 1):
        lo, hi = ranks[split - 1], ranks[split]
        if hi / lo < 1.25 or lo / ranks[0] > 1.15 or ranks[-1] / hi > 1.15:
            continue
        return sum((a >= hi) != (b >= hi) for a, b in zip(values, values[1:]))
    return 0


def checks():
    study["reference_checks"]()
    check(switches([1, 1, 1, 1, 1, 2, 2]) == 1, "single transition")
    check(switches([2, 1, 2, 1, 2, 1, 2]) == 6, "three returns")
    check(switches([2, 1, 1, 1, 1, 1, 1]) == 0, "one isolated point")
    check(switches([1, 1.25, 1, 1.25, 1, 1.25, 1]) == 6, "inclusive gap")
    check(switches([1, 2, 1.15, 2, 1, 2, 1]) == 6, "inclusive width")
    check(switches([1, 2, 1.16, 2, 1, 2, 1]) == 0, "excess width")
    for n in (7, 11):
        # With two exact levels and odd n a strict majority equals the median.
        # The current rule never extends. Of the C(n,k) words containing k
        # lows, exactly two place all lows at one end of the sequence.
        support = (n + 3) // 4
        expected = sum(comb(n, k) - 2 for k in range(support, n - support + 1))
        tied = sum((comb(n, k) - 2) * comb(n, n-k)
                   for k in range(support, n - support + 1))
        count = 0
        for mask in range(1 << n):
            values = [0.5 if mask & (1 << i) else 1.0 for i in range(n)]
            stats = summary(values)
            check(not unstable(stats), "odd binary sample has zero MAD")
            count += stats["cv"] > bound and switches(values) > 1
        check(count == expected, "two-level count excluding ordered steps")
        print(f"Two levels, n={n}, extend {count}/{2**n}, pooled tie {tied}/{2**(2*n)} "
              f"({100*tied/2**(2*n):.2f}%)")


def campaign(root):
    plan = json.loads((root / "plan.json").read_text(encoding="utf-8"))
    analysis = json.loads((root / "analysis.json").read_text(encoding="utf-8"))
    check(plan["blocks"] == len(analysis["pairs"]) == analysis["summary"]["complete"] == 12
          and plan["metric"] == "sequential_copy.multi" and plan["profile"] == "standard"
          and plan["arms"] == {"A": "respawn", "B": "persistent"} and plan["mib"] == 96
          and plan["cpu"] == [4, 22], "expected the complete 12-block campaign")
    for arm in ("A", "B"):
        cvs, mads, flagged = [], [], []
        above = current = extra = 0
        for i, pair in enumerate(analysis["pairs"], 1):
            label = f"b{i:02}-{arm}"
            rec = pair[arm]
            check(pair["i"] == i and rec["label"] == label
                  and pair["order"] == plan["order"][i-1], "block and arm")
            with (root / (label + ".csv")).open(encoding="utf-8", newline="") as file:
                rows = list(csv.DictReader(file))
            check(len(rows) == 9 and rec["n"] == 7, "expected two warmups and seven measured reps")
            for j, row in enumerate(rows):
                check(row["label"] == label and row["profile"] == "standard"
                      and row["metric"] == plan["metric"] and row["unit"] == "MiB/s"
                      and row["direction"] == "higher_is_better"
                      and row["module"] == "memory.bandwidth" and row["module_version"] == "3.0.0"
                      and row["warmup"] == ("true" if j < 2 else "false")
                      and int(row["rep"]) == (j if j < 2 else j - 2)
                      and all(0 < float(row[k]) and isfinite(float(row[k]))
                              for k in ("value", "duration_ms")), "complete ordered observations")
            values = [float(row["value"]) for row in rows[2:]]
            s = summary(values)
            count = switches(values)
            cvs.append(100 * s["cv"])
            mads.append(100 * 1.4826 * s["mad"] / s["median"])
            close(cvs[-1], rec["cv7"], "first-stage CV")
            close(mads[-1], rec["mad7"], "first-stage relative MAD")
            close(s["median"], rec["rate7"], "first-stage median")
            check(count == rec["band7"], "switch count")
            above += s["cv"] > bound
            current += unstable(s)
            if not unstable(s) and s["cv"] > bound and count > 1:
                flagged.append((i, count))
                extra += 7
        close(median(cvs), analysis["summary"][arm]["cv7"], "median CV")
        print(f"{arm} median CV {median(cvs):.2f}%, relative MAD {median(mads):.2f}%, "
              f"CV high {above}/12, current {current}/12, additional reps {extra}, "
              f"flagged blocks and switch counts {flagged}")

@cache
def tail_median(factor):
    """Population median of the occasional-tail mixture by CDF inversion."""
    noise = NormalDist(0.0, 0.02)
    lo, hi = sorted((1.0, factor))
    for _ in range(64):
        mid = (lo + hi) / 2
        cdf = ((1 - TAIL_WEIGHT) * noise.cdf(log(mid))
               + TAIL_WEIGHT * noise.cdf(log(mid / factor)))
        if cdf < 0.5:
            lo = mid
        else:
            hi = mid
    return (lo + hi) / 2


def trajectory(rng, scenario, n):
    if scenario in ORIGINAL:
        return study["trajectory"](rng, scenario, 2 * n)
    if scenario.startswith("Tail"):
        factor = 0.5 if scenario == "Tail down" else 2.0
        x = [(factor if rng.random() < TAIL_WEIGHT else 1.0) * exp(rng.gauss(0, 0.02))
             for _ in range(2 * n)]
        return x, tail_median(factor)
    if scenario.startswith("Step"):
        start, end = (1.0, 0.5) if scenario == "Step down" else (0.5, 1.0)
        change = rng.randrange(1, n)
        levels = [start] * change + [end] * (2 * n - change)
    else:
        check(scenario in ("Start high", "Start low"), "unknown scenario")
        levels = [1.0 if scenario == "Start high" else 0.5]
        for _ in range(1, 2 * n):
            levels.append(1.5 - levels[-1] if rng.random() < SWITCH else levels[-1])
    return [v * exp(rng.gauss(0, 0.01)) for v in levels], levels[-1]


def wilson(k, total):
    z = 1.96
    p = k / total
    center = p + z * z / (2 * total)
    width = z * sqrt((p * (1 - p) + z * z / (4 * total)) / total)
    scale = 100 / (1 + z * z / total)
    return max(0, scale * (center - width)), min(100, scale * (center + width))


def cell(n, scenario, trials):
    rng = Random(study["SEED"] + 100 * n + SCENARIOS.index(scenario))
    old = extra = cv_high = lost = old_large = new_large = old_gap = new_gap = 0
    old_abs = new_abs = delta_total = delta_sq = 0.0
    for _ in range(trials):
        x, target = trajectory(rng, scenario, n)
        a, b = summary(x[:n]), summary(x)
        current = unstable(a)
        high = a["cv"] > bound
        add = not current and high and switches(x[:n]) > 1
        old += current
        cv_high += high
        extra += add
        lost += add and switches(x) <= 1
        before = b if current else a
        after = b if current or add else a
        e0 = abs(before["median"] / target - 1)
        e1 = abs(after["median"] / target - 1)
        old_abs += e0
        new_abs += e1
        old_large += e0 > 0.20
        new_large += e1 > 0.20
        delta = e1 - e0
        delta_total += delta
        delta_sq += delta * delta
        if scenario == "Mixture":
            old_gap += 0.6 < before["median"] < 0.9
            new_gap += 0.6 < after["median"] < 0.9

    def pct(x):
        return 100 * x / trials

    avg = delta_total / trials
    se = sqrt(max(0.0, delta_sq - trials * avg**2) / (trials * (trials-1)))
    # A normal approximation can be misleading when the rules rarely differ.
    if extra >= 100:
        digits = 3 if 196 * se < 0.01 else 2
        difference = f"{100*avg:+.{digits}f} ± {196*se:.{digits}f}"
    elif extra:
        difference = f"{100*avg:+.4f} ({extra})"
    else:
        difference = "—"
    lo, hi = wilson(extra, trials)
    cost = 100 * extra / (trials + old)
    work = (f"| {scenario} | {n} | {pct(cv_high):.2f} | {pct(old):.2f} | "
            f"{pct(old+extra):.2f} | {extra} | {lo:.2f}–{hi:.2f} | {cost:.2f} |")
    errors = (f"| {scenario} | {n} | {pct(old_abs):.2f} | {pct(new_abs):.2f} | "
              f"{difference} | {pct(old_large):.2f} | {pct(new_large):.2f} |")
    detail = (f"{scenario}, n={n}, repeated separation lost in {lost}/{extra} extra batches"
              if extra else "")
    if scenario == "Mixture":
        detail += f", gap median {pct(old_gap):.2f}% to {pct(new_gap):.2f}%"
    return work, errors, detail


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pairs", type=Path, help="optional directory of 12 complete paired blocks")
    parser.add_argument("--observed-only", action="store_true", help="skip Monte Carlo")
    args = parser.parse_args()
    if args.observed_only and not args.pairs:
        parser.error("--observed-only requires --pairs")
    checks()
    if args.pairs:
        campaign(args.pairs)
    if args.observed_only:
        return
    print("Tail medians", tail_median(0.5), tail_median(2.0))
    rows = [cell(n, scenario, study["TRIALS"]) for scenario in SCENARIOS for n in (7, 11)]
    for i, header in enumerate(("Extensions and cost", "Absolute errors and large misses",
                                "Diagnostics on extra batches")):
        print("\n" + header)
        print("\n".join(row[i] for row in rows if row[i]))


if __name__ == "__main__":
    main()
