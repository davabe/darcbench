#!/usr/bin/env python3
"""Offline sampling and SHA sensitivity study. Python 3.10+ standard library only."""

from functools import cache
from math import comb, exp, floor, isclose, log, sqrt
from pathlib import Path
from random import Random
from tempfile import TemporaryDirectory
import argparse
import json
import subprocess

SEED = 20261215
TRIALS = 20_000
BOUND = 0.15
ROOT = Path(__file__).resolve().parents[1]
CPU_ANCHORS = {
    "single": dict(crypto_sha256=1900, compress_deflate=85, json_roundtrip=9500,
                   integer_sort=24, float_matmul=4800),
    "multi": dict(crypto_sha256=24000, compress_deflate=1050, json_roundtrip=118000,
                  integer_sort=280, float_matmul=58000),
}


def check(condition, message):
    if not condition:
        raise ValueError(message)


def add(values):
    # Left-to-right binary64 accumulation matches Rust's f64 Iterator::sum.
    total = 0.0
    for x in values:
        total += x
    return total


def median(ordered):
    half, odd = divmod(len(ordered), 2)
    return ordered[half] if odd else (ordered[half - 1] + ordered[half]) / 2


@cache
def endpoint(n):
    """Maximal zero-based endpoint with one tail <= 1/40, using integers."""
    tail = 0
    result = None
    for k in range(n // 2):
        tail += comb(n, k)
        if 40 * tail > 2**n:
            break
        result = k
    return result


def rust_endpoint(n):
    # Log-space recurrence in crates/darcbench-protocol/src/stats.rs.
    term = tail = -n * log(2)
    result = None
    for k in range(n // 2):
        if tail > log(0.025) + 16 * 2**-52:
            break
        result = k
        term += log(n - k) - log(k + 1)
        top = max(term, tail)
        tail = top + log(exp(tail - top) + exp(term - top))
    return result


def both_covered(n):
    """Exact joint coverage of nested n and 2n intervals under IID continuity."""
    k, j = endpoint(n), endpoint(2 * n)
    good = sum(comb(n, a) * comb(n, b)
               for a in range(n + 1) for b in range(n + 1)
               if k < a < n - k and j < a + b < 2 * n - j)
    return good / 2 ** (2 * n)


def coverage(n):
    k = endpoint(n)
    return 1 - 2 * sum(comb(n, i) for i in range(k + 1)) / 2**n


def summary(values):
    """The study concerns positive, finite samples with n >= 3."""
    x = sorted(values)
    n = len(x)
    m = median(x)
    mu = add(x) / n
    sd = sqrt(add((v - mu) * (v - mu) for v in x) / (n - 1))
    mad = median(sorted(abs(v - m) for v in x))
    k = endpoint(n)
    ci = None if k is None else [x[k], x[-1-k]]
    return dict(n=n, min=x[0], max=x[-1], mean=mu, median=m, stddev=sd,
                cv=sd / mu, mad=mad, ci95=ci)


def unstable(stats):
    return stats["cv"] > BOUND and 1.4826 * stats["mad"] / stats["median"] > BOUND


def reference_checks():
    for n in range(1, 257):
        check(endpoint(n) == rust_endpoint(n), f"binomial endpoint n={n}")
    for n, k in [(5, None), (6, 0), (7, 0), (11, 1), (14, 2), (22, 5)]:
        check(endpoint(n) == k, f"Rust profile vector n={n}")
    basic = summary([10, 12, 11, 13, 9])
    check(basic["median"] == basic["mean"] == 11 and basic["stddev"] == sqrt(2.5),
          "Rust summary_basic")
    check(summary([1, 2, 3, 4])["median"] == 2.5, "Rust even median")
    # Inputs of the_robust_spread_is_available_to_every_profile.
    for x, expected in [
        ([12398, 12401, 12405, 12410, 12412, 12418, 30100], False),
        ([100, 101, 99, 100.5, 260], False),
        ([14937, 15850, 16762, 17675, 18587, 19500, 20413, 21325, 22238, 23150, 24063], True),
    ]:
        check(unstable(summary(x)) == expected, "Rust relative MAD decision")


def close(actual, expected, field):
    check(isclose(actual, expected, rel_tol=1e-12, abs_tol=1e-14),
          f"{field} differs from Rust ({actual} vs {expected})")


def geometric(pairs):
    return exp(add(w * log(v) for v, w in pairs) / add(w for _, w in pairs))


def compute(metrics, factor):
    facets = {}
    all_ratios = []
    for suffix, anchors in CPU_ANCHORS.items():
        ratios = [(metrics[f"{name}.{suffix}"] * (factor if name == "crypto_sha256" else 1)
                   / anchor, 1) for name, anchor in anchors.items()]
        facets[suffix + "_core"] = 1000 * geometric(ratios)
        all_ratios.extend(ratios)
    return 1000 * geometric(all_ratios), facets


def total(card, cpu, multiplier):
    cats = [(cpu if c["key"] == "compute" else c["score"], c["weight"])
            for c in card["categories"]]
    raw = 1000 * geometric([(score / 1000, weight) for score, weight in cats]) * multiplier
    return min(raw, 4 * min(score for score, _ in cats)), raw


def corpus():
    files = sorted((ROOT / "corpus" / "2026-08").glob("run_*.json"))
    check(len(files) == 6, "expected the six archived field runs")
    retained = summary_only = changed = 0
    vectors = []
    rows = []
    for path in files:
        bundle = json.loads(path.read_text(encoding="utf-8"))
        card = bundle["scores"]
        check(card["scoring_model"] == "dbs/0.1.0-dev" and card["uncalibrated"]
              and not card["unreferenced_metrics"], "unexpected historical model or basket")
        cpu, cvs = {}, []
        for module in bundle["modules"]:
            name = module["module"]["id"]
            for metric in module["metrics"]:
                recorded = metric["summary"]
                if recorded["cv"] is not None:
                    cvs.append(recorded["cv"])
                if not metric.get("samples"):
                    summary_only += 1
                    continue
                positive = name in {"network.transfer", "web.static", "node.runtime", "php.runtime"}
                x = sorted(s["value"] for s in metric["samples"]
                           if not s["warmup"] and (not positive or s["value"] > 0))
                actual = summary(x)
                vectors.append(x)
                for field in ("n", "min", "max", "mean", "median", "stddev", "cv"):
                    close(actual[field], recorded[field], field)
                close(actual["median"], metric["value"], metric["key"])
                n = len(x)
                old = max(0, floor(n / 2 - 0.98 * sqrt(n)))
                legacy = None if n < 6 else [x[old], x[-old-1]]
                check(recorded["ci95"] == legacy, "historical median interval")
                retained += 1
                changed += actual["ci95"] != legacy
                if name == "cpu.mixed":
                    cpu[metric["key"]] = actual["median"]

        check(len(cpu) == 10, "incomplete CPU basket")
        cv = median(sorted(cvs))
        close(cv, card["median_cv"], "median CV")
        penalty = 0.9 + 0.1 * max(0, 1 - cv / 0.20)
        close(penalty, card["stability_multiplier"], "stability multiplier")
        base, facets = compute(cpu, 1)
        category = next(c for c in card["categories"] if c["key"] == "compute")
        close(base, category["score"], "Compute")
        close(base, card["efficiency_score"], "Efficiency on this basket")
        for key, value in facets.items():
            close(value, card["facets"][key], key)
        before, raw = total(card, base, penalty)
        close(before, card["total"], "Total")
        close(raw, card["uncapped_total"], "uncapped Total")
        boosted, new_facets = compute(cpu, 7)
        after, new_raw = total(card, boosted, penalty)
        for key in facets:
            close(new_facets[key] / facets[key], 7**0.2, "facet elasticity")
        close(boosted / base, 7**0.2, "Compute elasticity")
        weight = category["weight"] / add(c["weight"] for c in card["categories"])
        close(new_raw / raw, 7 ** (0.2 * weight), "uncapped Total elasticity")
        rows.append(f"| {path.stem[4:12]} | {card['profile']} | {base:.2f} | {boosted:.2f} "
                    f"| {before:.2f} | {after:.2f} | {100*(after/before-1):.2f}% "
                    f"| {'yes' if after < new_raw else 'no'} |")
    print(f"Rebuilt {retained} metrics, found {summary_only} summaries without samples "
          f"and {changed} intervals differing under the exact rule.")
    print("\n".join(rows))
    return vectors


def trajectory(rng, scenario, size):
    normal = rng.gauss
    if scenario == "IID":
        return [exp(normal(0, 0.22)) for _ in range(size)], 1.0
    if scenario == "AR":
        y = normal(0, 0.22)
        series = [exp(y)]
        for _ in range(1, size):
            y = 0.8 * y + normal(0, 0.22 * 0.6)
            series.append(exp(y))
        return series, 1.0
    if scenario == "Drift":
        return [exp(-0.60 * i / (size - 1) + normal(0, 0.08))
                for i in range(size)], exp(-0.60)
    if scenario == "Mixture":
        return [(0.5 if rng.random() < 0.5 else 1.0) * exp(normal(0, 0.01))
                for _ in range(size)], sqrt(0.5)
    raise ValueError(scenario)


def error(stats, target):
    return stats["median"] / target - 1


def hit(stats, target):
    lower, upper = stats["ci95"]
    return lower <= target <= upper


def trial_cell(n, scenario, seed):
    rng = Random(seed)
    early = full = adaptive = extended = cv_only = large_unflagged = flagged = 0
    signed = absolute = conditional = early_error = paired = paired_sq = 0.0
    for _ in range(TRIALS):
        x, target = trajectory(rng, scenario, 2 * n)
        a, b = summary(x[:n]), summary(x)
        extend = unstable(a)
        selected = b if extend else a
        early += hit(a, target)
        full += hit(b, target)
        adaptive += hit(selected, target)
        extended += extend
        cv_only += a["cv"] > BOUND
        flagged += unstable(selected)
        err = error(selected, target)
        signed += err
        absolute += abs(err)
        large_unflagged += abs(err) > 0.20 and not unstable(selected)
        if extend:
            conditional += error(a, target)
        else:
            early_error += error(a, target)
        difference = err - error(b, target)
        paired += difference
        paired_sq += difference * difference
    def pct(value):
        return 100 * value / TRIALS

    def cond(total, count):
        return f"{100*total/count:+.2f}" if count >= 100 else "—"

    mean_shift = paired / TRIALS
    se = sqrt(max(0, paired_sq - TRIALS * mean_shift**2) / (TRIALS * (TRIALS - 1)))
    coverage_row = (f"| {scenario} | {n} | {pct(early):.2f} | {pct(full):.2f} | "
                    f"{pct(adaptive):.2f} | {pct(cv_only):.2f} | {pct(extended):.2f} | "
                    f"{pct(flagged):.2f} | {pct(large_unflagged):.2f} |")
    error_row = (f"| {scenario} | {n} | {pct(signed):+.2f} | {pct(absolute):.2f} | "
                 f"{cond(early_error, TRIALS-extended)} | {cond(conditional, extended)} | "
                 f"{100*mean_shift:+.2f} ± {196*se:.2f} |")
    return coverage_row, error_row


def rust_check(rlib, vectors):
    """Optional direct cross-check against the locally built Rust library."""
    source = """
use std::io::{self, BufRead};
fn main() {
    for line in io::stdin().lock().lines() {
        let x: Vec<f64> = line.unwrap().split_whitespace().map(|s| s.parse().unwrap()).collect();
        let s = darcbench_protocol::stats::summarize(&x).unwrap();
        let (lo, hi) = s.ci95.unwrap_or((-1., -1.));
        println!("{} {} {} {} {} {} {} {} {} {} {}", s.n, s.min, s.max,
                 s.mean, s.median, s.stddev, s.cv.unwrap(), s.mad.unwrap(),
                 lo, hi, u8::from(s.is_unstable(0.15)));
    }
}
"""
    rng = Random(SEED)
    for scenario in ("IID", "AR", "Drift", "Mixture"):
        for n in (7, 11):
            for _ in range(64):
                x, _ = trajectory(rng, scenario, 2 * n)
                vectors.extend([x[:n], x])
    with TemporaryDirectory(prefix="darcbench-sampling-") as tmp:
        executable = Path(tmp) / "check"
        subprocess.run(["rustc", "--edition=2021", "-C", "codegen-units=1",
                        "--extern", f"darcbench_protocol={rlib}", "-L",
                        f"dependency={rlib.parent / 'deps'}", "-o", executable, "-"],
                       input=source, text=True, timeout=30, check=True)
        data = "".join(" ".join(map(repr, vector)) + "\n" for vector in vectors)
        result = subprocess.run([executable], input=data, text=True, capture_output=True,
                                timeout=15, check=True)
    for x, line in zip(vectors, result.stdout.splitlines(), strict=True):
        s = summary(x)
        expected = [s[k] for k in ("n", "min", "max", "mean", "median", "stddev", "cv", "mad")]
        expected.extend(s["ci95"] or [-1, -1])
        expected.append(int(unstable(s)))
        for a, b in zip(expected, map(float, line.split()), strict=True):
            close(a, b, "Rust live comparison")
    print(f"Direct Rust comparison passed for {len(vectors)} vectors.")


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--check-rust", type=Path, metavar="RLIB",
                      help="also compare with a local debug build of darcbench-protocol")
    options = args.parse_args()
    reference_checks()
    vectors = corpus()
    if options.check_rust:
        rust_check(options.check_rust.resolve(strict=True), vectors)
    print("\nExact rank intervals and joint coverage")
    for n in (7, 11):
        print(f"| {n} | {endpoint(n)} | {100*coverage(n):.5f} | {endpoint(2*n)} "
              f"| {100*coverage(2*n):.5f} | {100*(coverage(n)+coverage(2*n)-1):.5f} "
              f"| {100*both_covered(n):.5f} |")
    rows = [trial_cell(n, name, SEED + 100*n + index)
            for index, name in enumerate(("IID", "AR", "Drift", "Mixture"))
            for n in (7, 11)]
    print(f"\nContainment and spread decisions across {TRIALS} trials per cell")
    print("\n".join(row[0] for row in rows))
    print("\nSigned error, absolute error, conditional first-stage errors, paired shift")
    print("\n".join(row[1] for row in rows))


if __name__ == "__main__":
    main()
