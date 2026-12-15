#!/usr/bin/env python3
"""Paired sensitivity of a 200 ms calibration search to synthetic scheduling pauses.

Python 3.10+, standard library only. All methods consume prefixes of the same
per-trial random sequence. Rates are never observed or used for selection.
The 20 ms floor applies to ordinary work after calibration, excluding a pause.
"""

import csv
from math import floor, sqrt
from random import Random
from statistics import median
import sys

TARGET = 200.0
DECISION = TARGET / 4
LIMIT = 1 << 24
SEED = 20261215
TRIALS = 10_000
METHODS = ("single", "confirm", "median3")


def search(method, trial):
    observations = iter(trial)
    count = 0
    elapsed = 0.0

    def probe(n):
        nonlocal count, elapsed
        intercept, cost, stall = next(observations)
        value = intercept + n * cost + stall
        elapsed += value
        count += 1
        return value

    n = 1
    while True:
        t = probe(n)
        if t >= DECISION and method != "single":
            other = probe(n)
            if method == "median3" or other < DECISION or max(t, other) > 2 * min(t, other):
                t = median((t, other, probe(n)))
            else:
                t = (t + other) / 2
        if t >= DECISION:
            selected = min(LIMIT, max(1, floor(n * (TARGET / t) + 0.5)))
            return selected, count, elapsed
        if n >= LIMIT:
            return LIMIT, count, elapsed
        n = min(LIMIT, int(n * max(2.0, min(16.0, DECISION / t))))


def trial(rng, probability, persistence):
    # With probability persistence keep the last state, otherwise redraw.
    cost = 10 ** rng.uniform(-2, 2)
    setup = rng.uniform(0.0, 2.0)
    slow = rng.random() < probability
    records = []
    for _ in range(75):
        if rng.random() >= persistence:
            slow = rng.random() < probability
        records.append((setup, cost * rng.uniform(0.9, 1.1), 1000.0 if slow else 0.0))
    return setup, cost, records


def main():
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(("p_pause", "p_keep", "method", "trials", "short_pct", "delta_pp",
                     "paired_mc_se_pp", "mean_probes", "mean_timed_probe_ms", "median_clean_ms"))
    for pause, keep in ((0, 0), (.01, 0), (.05, 0), (.10, 0), (.05, .5), (.05, .9)):
        rng = Random(SEED)
        batches = {name: [] for name in METHODS}
        for _ in range(TRIALS):
            setup, cost, records = trial(rng, pause, keep)
            for name in METHODS:
                n, count, elapsed = search(name, records)
                clean = setup + n * cost
                batches[name].append((int(clean < 20), count, elapsed, clean))
        for name, rows in batches.items():
            short, counts, elapsed, clean = zip(*rows)
            changes = [x - base[0] for x, base in zip(short, batches["single"])]
            delta = sum(changes) / TRIALS
            se = sqrt(sum((v - delta)**2 for v in changes) / (TRIALS * (TRIALS - 1)))
            writer.writerow((pause, keep, name, TRIALS, round(100 * sum(short) / TRIALS, 4),
                             round(100 * delta, 4), round(100 * se, 4),
                             round(sum(counts) / TRIALS, 3), round(sum(elapsed) / TRIALS, 2),
                             round(median(clean), 2)))


if __name__ == "__main__":
    main()
