#!/usr/bin/env python3
"""Measure CPU sensitivity to an executable change on one dedicated host.

Read four private Standard CPU-only observations in chronological order.
Verify each signature, result and event log locally. This experiment cannot
make different executables comparable or establish a hardware result.
"""

import argparse
from datetime import datetime
import json
import math
from pathlib import Path
import re
import runpy
import subprocess
import sys

SCRIPTS = Path(__file__).resolve().parent
field = runpy.run_path(str(SCRIPTS / "field-study.py"))
offline = runpy.run_path(str(SCRIPTS / "calibration.py"))
PROFILE = [{"id": "cpu.mixed", "version": "4.0.0"}]
UNITS = {f"{kernel}.{shape}": unit for kernel, unit in (
    ("crypto_sha256", "MiB/s"), ("compress_deflate", "MiB/s"),
    ("json_roundtrip", "ops/s"), ("integer_sort", "Melem/s"), ("float_matmul", "MFLOP/s"),
) for shape in ("single", "multi")}


class Refusal(Exception):
    """A fixed message that is safe to display without private report fields."""


def require(condition, message):
    if not condition:
        raise Refusal(message)


def check_verdict(verdict):
    # A single CPU module is a custom plan. Additional variance, temperature,
    # completeness or environment findings cannot be silently discarded.
    require(verdict["state"] == "custom" and verdict["validator_version"] == offline["VALIDATOR"],
            "Unexpected verdict or validator")
    reasons = verdict["reasons"]
    missing = {"memory.bandwidth", "storage.mixed", "network.transfer", "web.static"}
    require(len(reasons) == 5 and "custom_profile" in reasons and all(
        {"required_module_missing": {"module": module}} in reasons for module in missing
    ), "Unexpected validation findings")


def observation(bundle, checked):
    evidence, log = checked["evidence"], checked["event_log"]
    require(all(x is True for x in (
        checked["signature_valid"], checked["scores_recomputed_match"], checked["score_card_matched"],
        log["consistent"], log["telemetry_recomputed"], evidence["consistent"],
    )), "Incomplete signature, score, evidence or replay verification")
    require(evidence["contract_checked_modules"] == 1 and evidence["sampled_metrics"] == len(UNITS)
            and evidence["summary_only_metrics"] == 0
            and all(evidence[key] == 0 for key in offline["GAPS"]), "Incomplete CPU coverage")
    check_verdict(checked["verdict"])
    check_verdict(bundle["verdict"])
    meta, run, scores = bundle["meta"], bundle["run"], bundle["scores"]
    require(meta["agent_version"] == field["VERSION"] and meta["build_profile"] == "release"
            and meta["build_target"] in ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl")
            and checked.get("agent_build_hash") == meta.get("agent_build_hash")
            and scores["scoring_model"] == field["MODEL"] and scores["uncalibrated"] is True
            and scores["total_is_standard"] is False, "Unexpected build or model")
    require(run["state"] == "completed" and not run.get("stopped_because")
            and not run.get("comparability_not_recorded") and run["profile"] == "custom"
            and run["workload_profile"] == "standard" and run["modules"] == PROFILE
            and run.get("cycle_target_minutes") is None, "Expected a completed Standard CPU-only run")
    require(field["check_machine"](bundle["environment"]) == "bare_metal",
            "The build study requires bare metal")
    module, = bundle["modules"]
    require(module["module"] == PROFILE[0] and module["cycle"] == 0
            and module["status"] == "completed"
            and all(note["code"] == "informational" for note in module["warnings"]),
            "Unexpected module version, status or warnings")
    ctx = module["context"]
    sampling = ctx["sampling"]
    require((ctx["target_rep_ms"], sampling["base_reps"], sampling["max_reps"],
             sampling["stability_bound"]) == (field["TARGET_MS"], 7, 14, 0.15)
            and ctx["calibration_policy"] == "confirm_threshold_v1"
            and type(ctx["threads"]) is int and ctx["threads"] > 0, "Unexpected sampling policy")
    samples = {}
    for metric in module["metrics"]:
        key = metric["key"]
        require(key in UNITS and key not in samples and UNITS[key] == metric["unit"]
                and metric["direction"] == "higher_is_better", "Missing, repeated or changed metric")
        samples[key] = field["measure"](metric, "cpu.mixed", ctx)
    require(samples.keys() == UNITS.keys(), "Incomplete metric set")
    thermal = bundle["telemetry"]
    ticks = thermal["samples"]
    require(ticks > 0 and ticks == log["telemetry_ticks"] == thermal["cpu_samples"]
            and 0 < thermal["cpu_temp_c_max"] < field["MAX_C"]
            and ticks == thermal["cpu_critical_margin_samples"]
            and thermal["cpu_critical_margin_c_min"] > 5
            and not thermal.get("cpu_critical_margin_partial", False), "CPU or thermal coverage gap")
    return samples, (meta["build_target"], run["environment_digest"], ctx["threads"],
                     ctx["darcbench.comparability"]["fingerprint"])


def changes(series, order):
    """Ratios always use B/A, including the pair that ran B first."""
    a, b = ([series[i] for i, label in enumerate(order) if label == arm] for arm in "AB")

    def shift(base, candidate):
        # Equal weight per adjacent pair, independent of adaptive sample count.
        return 100 * math.expm1(sum(math.log(y / x) for x, y in zip(base, candidate)) / 2)

    baseline = [item["median"] for item in a]
    candidate = [item["median"] for item in b]
    bounds = []
    for lo, hi in ((1, 0), (0, 1)):
        bounds.append(shift([item["median_after_one_replacement"][lo] for item in a],
                            [item["median_after_one_replacement"][hi] for item in b]))
    paired = [100 * (y / x - 1) for x, y in zip(baseline, candidate)]
    return {
        "medians": [s["median"] for s in series],
        "iterations_per_rep": [s["work_per_rep"] for s in series],
        "measurements": [s["n"] for s in series],
        "within_cv": [s["within_cv"] for s in series],
        "pair_b_over_a_pct": paired,
        "geometric_change_pct": shift(baseline, candidate),
        "first_seven_change_pct": shift([s["first_seven"] for s in a], [s["first_seven"] for s in b]),
        "one_replacement_per_run_pct": bounds,
        "pairs_same_sign": min(paired) > 0 or max(paired) < 0,
        "geometric_sign_survives_replacement": bounds[0] > 0 or bounds[1] < 0,
    }


def study(folders, baseline, candidate, load):
    require(len(folders) == 4 and baseline != candidate
            and all(re.fullmatch("[a-f0-9]{64}", h) for h in (baseline, candidate)),
            "Supply two different executable SHA-256 digests and four observations")
    arms = {"sha256:" + baseline: "A", "sha256:" + candidate: "B"}
    order, seen, facts, previous = "", set(), None, None
    metrics, telemetry = [], []
    for index, folder in enumerate(folders, 1):
        try:
            bundle, checked = load(folder)
            item, identity = observation(bundle, checked)
            key = checked["agent_build_hash"]
            require(key in arms, "Unrecognised producing executable")
            order += arms[key]
            require(all(identity) and (facts is None or facts == identity),
                    "Inventory, target, worker count or workload settings changed")
            facts = identity
            run = bundle["run"]
            ids = {checked["digest"], run["events_digest"], run["run_id"]}
            require(all(ids) and len(ids) == 3 and seen.isdisjoint(ids), "Repeated run or evidence")
            seen.update(ids)
            start, end = (datetime.fromisoformat(run[k]) for k in ("started_at", "finished_at"))
            require(start.tzinfo and end.tzinfo and start < end and (previous is None or previous < start),
                    "Run times overlap or are out of order")
            metrics.append(item)
            signals = {k: bundle["telemetry"].get(k) for k in (
                "samples", "cpu_temp_c_max", "cpu_critical_margin_c_min", "cpu_steal_pct_max",
                "cpu_external_busy_pct_max", "swap_used_bytes_max",
            )}
            signals["gap_s"] = (start - previous).total_seconds() if previous else None
            telemetry.append(signals)
            previous = end
        except Refusal as error:
            raise Refusal(f"Run {index}. {error}") from None
        except (field["Stop"], OSError, ValueError, ArithmeticError, TypeError, KeyError,
                IndexError, AttributeError, RecursionError, subprocess.SubprocessError):
            raise Refusal(f"Run {index}. Unreadable or unverified evidence") from None
    require(order in ("ABBA", "BAAB"), "Expected ABBA or BAAB in chronological order")
    return {
        "schema": "darcbench.build-drift/1", "diagnostic_only": True,
        "baseline_sha256": baseline, "candidate_sha256": candidate,
        "order": order, "target": facts[0], "threads": facts[2], "workload": PROFILE[0],
        "telemetry": telemetry,
        "metrics": {key: {"unit": unit, **changes([m[key] for m in metrics], order)}
                    for key, unit in UNITS.items()},
    }


def table(report):
    print(f"{report['order']}   {report['target']}   {report['threads']} workers")
    print("CPU diagnostic only. Different executables remain incomparable.")
    print("B/A change (%)              Pair 1  Pair 2  Geom.  First 7  One change per run")
    for key, summary in report["metrics"].items():
        x, y = summary["pair_b_over_a_pct"]
        lo, hi = summary["one_replacement_per_run_pct"]
        flag = "" if summary["pairs_same_sign"] and summary["geometric_sign_survives_replacement"] else " *"
        print(f"{key:<26} {x:+6.2f}  {y:+6.2f} {summary['geometric_change_pct']:+6.2f}"
              f"   {summary['first_seven_change_pct']:+6.2f}  [{lo:+6.2f}, {hi:+6.2f}]{flag}")
    print("Bounds replace one measurement in each run. They are sensitivity limits only.")
    print("* Pair signs differ, a pair is flat or the bounds include zero.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", type=Path, required=True, help="trusted local verifier")
    parser.add_argument("--sha256", required=True, help="trusted verifier executable SHA-256")
    parser.add_argument("--baseline", required=True, help="expected executable SHA-256 for A")
    parser.add_argument("--candidate", required=True, help="expected executable SHA-256 for B")
    parser.add_argument("--table", action="store_true", help="print a terminal summary instead of JSON")
    parser.add_argument("directories", nargs=4, type=Path, help="private directories with bundle.json and events.ndjson")
    args = parser.parse_args()
    try:
        agent = args.agent.resolve(strict=True)

        def load(folder):
            require(field["digest"](agent) == args.sha256, "Verifier SHA-256 mismatch")
            require((folder / "bundle.json").stat().st_size <= 16 << 20 and
                    (folder / "events.ndjson").stat().st_size <= 32 << 20, "Oversized study evidence")
            return offline["verify"](agent, folder)

        report = study(args.directories, args.baseline, args.candidate, load)
        report["verifier_sha256"] = args.sha256
        encoded = json.dumps(report, indent=2, allow_nan=False)
        if args.table:
            table(report)
        else:
            print(encoded)
        return 0
    except Refusal as error:
        parser.error(str(error))
    except (OSError, RuntimeError, ValueError, ArithmeticError, TypeError):
        parser.error("Cannot read the verifier or produce a finite report")


if __name__ == "__main__":
    sys.exit(main())
