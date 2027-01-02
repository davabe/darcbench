#!/usr/bin/env python3
"""Offline sensitivity analysis for one complete, locally reviewed field report.

The report is unsigned. These diagnostics cannot establish provenance,
predict scheduling effects or qualify scoring anchors.
"""

import argparse
import json
import math
from pathlib import Path
import runpy
import statistics

kit = runpy.run_path(str(Path(__file__).with_name("field-study.py")))
ARCHIVED_PLANS = (
    {"cpu.mixed": "2.0.0", "memory.bandwidth": "4.0.0"},
    {"cpu.mixed": "3.0.0", "memory.bandwidth": "4.0.0"},
)
TARGET = kit["TARGET_MS"]
LIMIT = 1 << 24  # darcbench-core/src/harness.rs MAX_CALIBRATION_ITERATIONS


class VersionMismatch(ValueError):
    """Fixed diagnostic safe to display without echoing private report fields."""


def positive(value):
    return type(value) in (int, float) and math.isfinite(value) and value > 0


def unique(items):
    result = dict(items)
    if len(result) != len(items):
        raise ValueError("Duplicate field in report")
    return result


def proposal(work, warmups):
    """Select a hypothetical count using only information before measurement."""
    if type(work) is not int or not 1 <= work <= LIMIT:
        raise ValueError("Invalid work count")
    if len(warmups) != 2 or not all(map(positive, warmups)):
        raise ValueError("Expected two warm-up times")
    if min(warmups) <= TARGET <= max(warmups):
        return work
    closer = min(warmups, key=lambda ms: abs(ms - TARGET))
    factor = min(1.25, max(0.8, TARGET / closer))
    return min(LIMIT, max(1, math.floor(work * factor + 0.5)))


def sensitivity(items):
    observed, projected = [], []
    for item in items:
        work = item["work_per_rep"]
        alternative = proposal(work, item["warmup_ms"])
        elapsed = item["duration_ms"]
        if not positive(elapsed):
            raise ValueError("Invalid median elapsed time")
        observed.append(abs(elapsed - TARGET) / TARGET)
        # Fixed time per work unit. Real setup and frequency effects can differ.
        projected.append(abs(elapsed * (alternative / work) - TARGET) / TARGET)

    def describe(errors):
        return {"median": statistics.median(errors), "worst": max(errors),
                "over_10_percent": sum(e > 0.1 for e in errors)}

    return {
        "series": len(observed),
        "observed_abs_error_fraction": describe(observed),
        "projected_abs_error_fraction": describe(projected),
        "improved": sum(b < a for a, b in zip(observed, projected)),
        "worsened": sum(b > a for a, b in zip(observed, projected)),
    }


def checked_runs(report):
    if (report["version"] != kit["VERSION"]
            or report["mode"] != "collect" or report["status"] != "complete"
            or not isinstance(report["runs"], list) or len(report["runs"]) != kit["ATTEMPTS"]):
        raise ValueError("Expected a complete field series")
    runs = report["runs"]
    # Multiple RC3 workload plans share a report schema and metric counts.
    if report["schema"] == kit["SCHEMA"]:
        versions = report.get("module_versions")
        if versions not in (kit["MODULE_VERSIONS"], *ARCHIVED_PLANS):
            raise VersionMismatch("Missing or unsupported field workload versions")
        if any(run.get("module_versions") != versions for run in runs):
            raise VersionMismatch("Field run workload versions differ from the report plan")
    elif report["schema"] == "darcbench.field/1":
        if any("module_versions" in item for item in [report, *runs]):
            raise VersionMismatch("Mixed field report formats")
    else:
        raise ValueError("Unexpected field report schema")
    keys = runs[0]["metrics"].keys()
    if any(not isinstance(key, str) or not key.isascii() or not key.isprintable() or len(key) > 80
           for key in keys):
        raise ValueError("Invalid metric key")
    if any(run["metrics"].keys() != keys for run in runs):
        raise ValueError("Metric set changed")
    groups = {}
    for name, (_, count) in kit["WORKLOADS"].items():
        groups[name] = [key for key in keys if key.startswith(name + ".")]
        if len(groups[name]) != count:
            raise ValueError("Unexpected module metric count")
    if sum(n for _, n in kit["WORKLOADS"].values()) != len(keys):
        raise ValueError("Unexpected module")
    for run in runs:
        for item in run["metrics"].values():
            n = item.get("n")
            if type(n) is not int or n not in (7, 14):
                raise ValueError("Invalid sample count")
            if not isinstance(item.get("unit"), str) or not item["unit"].strip():
                raise ValueError("Invalid metric unit")
            if (not all(positive(item.get(k)) for k in ("median", "first_seven", "duration_ms"))
                    or (n == 7 and item["median"] != item["first_seven"])):
                raise ValueError("Invalid run medians")
            cv = item.get("within_cv")
            # One nonzero value maximises sample CV at sqrt(n). Allow for rounding.
            if type(cv) not in (int, float) or not 0 <= cv <= math.sqrt(n) * (1 + 1e-12):
                raise ValueError("Invalid within-run CV")
    if kit["summarise"](runs) != report["summary"]:
        raise ValueError("Summary differs from runs")
    return runs, groups


def study(report):
    runs, groups = checked_runs(report)
    versions = report.get("module_versions")
    results = {"module_versions": versions, "archive_only": versions != kit["MODULE_VERSIONS"]}
    for name, subset in groups.items():
        results[name] = sensitivity([run["metrics"][key] for run in runs for key in subset])
    results["all"] = sensitivity([item for run in runs for item in run["metrics"].values()])
    return results


def review_header(report):
    versions = report.get("module_versions")
    plan = (" | ".join(f"{name}@{versions[name]}" for name in kit["WORKLOADS"])
            if versions else "workload versions unrecorded")
    if versions != kit["MODULE_VERSIONS"]:
        plan = "Archive only | " + plan
    return ["Private field review | five runs | unsigned | uncalibrated", plan]


def drift(report):
    """Show ordered performance changes without hiding intermediate reversals."""
    runs, _ = checked_runs(report)
    lines = review_header(report) + [
        "CV7 and CV compare the first-seven and selected medians across runs.",
        "Peak is the largest within-run CV. Run gives its first occurrence.",
        "R2-R5 compare selected performance with run 1. Positive means faster.",
        "Ext counts extensions. Rows are sorted by descending Peak.",
        "", f"{'Metric':<42} {'CV7':>8} {'CV':>8} {'Peak':>8} {'Run':>4}"
            f" {'R2':>9} {'R3':>9} {'R4':>9} {'R5':>9} {'Ext':>4}"]
    rows = sorted(report["summary"].items(), key=lambda row: (-row[1]["max_within_cv"], row[0]))
    for key, summary in rows:
        items = [run["metrics"][key] for run in runs]
        first = items[0]["median"]
        within = [item["within_cv"] for item in items]
        peak = max(within)
        if summary["direction"] == "higher_is_better":
            ratios = [item["median"] / first for item in items[1:]]
        elif summary["direction"] == "lower_is_better":
            ratios = [first / item["median"] for item in items[1:]]
        else:
            raise ValueError("Unknown metric direction")
        if not all(positive(ratio) and math.isfinite(ratio * 100) for ratio in ratios):
            raise ValueError("Invalid performance ratio")
        changes = " ".join(f"{ratio - 1:+9.2%}" for ratio in ratios)
        lines.append(f"{key:<42} {summary['first_seven']['cv']:8.2%} {summary['selected']['cv']:8.2%} "
                     f"{peak:8.2%} {within.index(peak) + 1:4d} {changes} {summary['extensions']:4d}")
    return "\n".join(lines)


def review(report):
    """Private terminal view. Keep the rate, timing and repetition decisions separate."""
    runs, _ = checked_runs(report)
    rows = []
    for key, summary in report["summary"].items():
        shifts = []
        for run in runs:
            item = run["metrics"][key]
            limits = item.get("median_after_one_replacement")
            if not isinstance(limits, list) or len(limits) != 2:
                raise ValueError("Expected two replacement bounds")
            low, high = limits
            middle = item["median"]
            if not all(map(positive, (low, middle, high))) or not low <= middle <= high:
                raise ValueError("Invalid replacement range")
            shifts.append(max((middle - low) / middle, (high - middle) / middle))
        worst = max(shifts)
        rows.append((summary["selected"]["cv"], key, worst,
                     shifts.index(worst) + 1, summary["extensions"]))
    lines = review_header(report) + [
        "CV across run medians. Shift is the largest possible median change",
        "after replacing one measured value at fixed n. Run identifies that attempt.",
        "Ext counts actual extensions. Rows are sorted by descending CV.",
        "", f"{'Metric':<42} {'CV':>8} {'Shift':>9} {'Run':>4} {'Ext':>4}"]
    for cv, key, worst, attempt, extensions in sorted(rows, key=lambda r: (-r[0], r[1])):
        lines.append(f"{key:<42} {cv:8.2%} {worst:9.2%} {attempt:4d} {extensions:4d}")
    return "\n".join(lines)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--review", action="store_true",
                      help="Show between-run variability and one-observation sensitivity")
    mode.add_argument("--drift", action="store_true",
                      help="Compare within-run variability and ordered changes from the first run")
    args = parser.parse_args()
    try:
        report = json.loads(args.report.read_bytes(), object_pairs_hook=unique)
        if args.drift:
            print(drift(report))
        elif args.review:
            print(review(report))
        else:
            print(json.dumps(study(report), indent=2, allow_nan=False))
    except VersionMismatch as exc:
        parser.error(str(exc))
    except (KeyError, ValueError, TypeError, AttributeError, OSError, ArithmeticError,
            RecursionError, kit["Stop"]):
        field = ("valid medians, directions and within-run CVs" if args.drift else
                 "median replacement bounds" if args.review else "warm-up durations")
        parser.error(f"Need one complete report with consistent workload versions, matching summaries and {field}")
