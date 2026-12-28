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
TARGET = kit["TARGET_MS"]
LIMIT = 1 << 24  # darcbench-core/src/harness.rs MAX_CALIBRATION_ITERATIONS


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


def study(report):
    if (report["schema"] != "darcbench.field/1" or report["version"] != kit["VERSION"]
            or report["mode"] != "collect" or report["status"] != "complete"
            or len(report["runs"]) != kit["ATTEMPTS"]):
        raise ValueError("Expected a complete field series")
    runs = report["runs"]
    keys = runs[0]["metrics"].keys()
    if any(run["metrics"].keys() != keys for run in runs):
        raise ValueError("Metric set changed")
    if kit["summarise"](runs) != report["summary"]:
        raise ValueError("Summary differs from runs")
    results = {}
    for name, (_, count) in kit["WORKLOADS"].items():
        subset = [key for key in keys if key.startswith(name + ".")]
        if len(subset) != count:
            raise ValueError("Unexpected module metric count")
        results[name] = sensitivity([run["metrics"][key] for run in runs for key in subset])
    if sum(n for _, n in kit["WORKLOADS"].values()) != len(keys):
        raise ValueError("Unexpected module")
    results["all"] = sensitivity([item for run in runs for item in run["metrics"].values()])
    return results


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(study(json.loads(args.report.read_bytes())), indent=2, allow_nan=False))
    except (KeyError, ValueError, TypeError, OSError, ArithmeticError, kit["Stop"]):
        parser.error("Need one complete report with matching summaries and warm-up durations")
