#!/usr/bin/env python3
"""Offline sensitivity analysis for one complete, locally reviewed field report.

The report is unsigned. This simulation cannot establish provenance, change
the measured rates, predict scheduling effects or qualify scoring anchors.
"""

import argparse
import json
import math
from pathlib import Path
import runpy
import statistics

kit = runpy.run_path(str(Path(__file__).with_name("field-study.py")))
ARCHIVED_PLAN = {"cpu.mixed": "2.0.0", "memory.bandwidth": "4.0.0"}
TARGET = kit["TARGET_MS"]
LIMIT = 1 << 24  # darcbench-core/src/harness.rs MAX_CALIBRATION_ITERATIONS


class VersionMismatch(ValueError):
    """Fixed diagnostic safe to display without echoing private report fields."""


def positive(value):
    return type(value) in (int, float) and math.isfinite(value) and value > 0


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
            or len(report["runs"]) != kit["ATTEMPTS"]):
        raise ValueError("Expected a complete field series")
    runs = report["runs"]
    # Multiple RC3 workload plans share a report schema and metric counts.
    if report["schema"] == kit["SCHEMA"]:
        versions = report.get("module_versions")
        if versions not in (kit["MODULE_VERSIONS"], ARCHIVED_PLAN):
            raise VersionMismatch("Missing or unsupported field workload versions")
        if any(run.get("module_versions") != versions for run in runs):
            raise VersionMismatch("Field run workload versions differ from the report plan")
    elif report["schema"] == "darcbench.field/1":
        if any("module_versions" in item for item in [report, *runs]):
            raise VersionMismatch("Mixed field report formats")
    else:
        raise ValueError("Unexpected field report schema")
    keys = runs[0]["metrics"].keys()
    if any(run["metrics"].keys() != keys for run in runs):
        raise ValueError("Metric set changed")
    if kit["summarise"](runs) != report["summary"]:
        raise ValueError("Summary differs from runs")
    groups = {}
    for name, (_, count) in kit["WORKLOADS"].items():
        groups[name] = [key for key in keys if key.startswith(name + ".")]
        if len(groups[name]) != count:
            raise ValueError("Unexpected module metric count")
    if sum(n for _, n in kit["WORKLOADS"].values()) != len(keys):
        raise ValueError("Unexpected module")
    for run in runs:
        for item in run["metrics"].values():
            if type(item["n"]) is not int or item["n"] not in (7, 14):
                raise ValueError("Invalid sample count")
    return runs, groups


def study(report):
    runs, groups = checked_runs(report)
    versions = report.get("module_versions")
    results = {"module_versions": versions, "archive_only": versions != kit["MODULE_VERSIONS"]}
    for name, subset in groups.items():
        results[name] = sensitivity([run["metrics"][key] for run in runs for key in subset])
    results["all"] = sensitivity([item for run in runs for item in run["metrics"].values()])
    return results


def review(report):
    """Private terminal view. Keep the rate, timing and repetition decisions separate."""
    runs, _ = checked_runs(report)
    rows = []
    for key, summary in report["summary"].items():
        if not isinstance(key, str) or not key.isascii() or not key.isprintable() or len(key) > 80:
            raise ValueError("Invalid metric key")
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
    versions = report.get("module_versions")
    plan = (" | ".join(f"{name}@{versions[name]}" for name in kit["WORKLOADS"])
            if versions else "workload versions unrecorded")
    if versions != kit["MODULE_VERSIONS"]:
        plan = "Archive only | " + plan
    lines = ["Private field review | five runs | unsigned | uncalibrated", plan,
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
    parser.add_argument("--review", action="store_true",
                        help="Show between-run variability and one-observation sensitivity")
    args = parser.parse_args()
    try:
        report = json.loads(args.report.read_bytes())
        print(review(report) if args.review else json.dumps(study(report), indent=2, allow_nan=False))
    except VersionMismatch as exc:
        parser.error(str(exc))
    except (KeyError, ValueError, TypeError, AttributeError, OSError, ArithmeticError, kit["Stop"]):
        field = "median replacement bounds" if args.review else "warm-up durations"
        parser.error(f"Need one complete report with consistent workload versions, matching summaries and {field}")
