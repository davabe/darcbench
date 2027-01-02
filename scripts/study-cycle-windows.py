#!/usr/bin/env python3
"""Check how much adjacent windows differ inside one verified Endurance run.

Supports Custom CPU and/or RAM recordings with five measured repetitions.
All windows are descriptive. Reusing a cycle in a sensitivity check does
not create another observation. Nothing here scores or ranks a machine.
"""
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import re
import runpy
from statistics import median
import subprocess

kit = runpy.run_path(str(Path(__file__).with_name("recording.py")))
replay = kit["replay"]
Refusal, require = kit["Refusal"], kit["require"]
CPU, RAM = "cpu.mixed", "memory.bandwidth"
UNITS = {
    CPU: {f"{op}.{shape}": unit for op, unit in (
        ("crypto_sha256", "MiB/s"), ("compress_deflate", "MiB/s"),
        ("json_roundtrip", "ops/s"), ("integer_sort", "Melem/s"),
        ("float_matmul", "MFLOP/s"),
    ) for shape in ("single", "multi")},
    RAM: {f"{op}.{shape}": "MiB/s" for op in (
        "sequential_read", "sequential_write", "sequential_copy", "triad",
        "random_read", "cache_read",
    ) for shape in ("single", "multi")} | {"latency_random.single": "ns"},
}
LENGTHS = (1, 3, 5, 9, 15, 31)
LEVELS = (1, 3, 5, 10)


def validate(bundle, checked):
    evidence, log, run = checked["evidence"], checked["event_log"], bundle["run"]
    require(all(v is True for v in (
        checked["signature_valid"], checked["scores_recomputed_match"], checked["score_card_matched"],
        log["consistent"], log["telemetry_recomputed"], evidence["consistent"],
    )) and not log["interrupted_streams"] and log["signed_prefix"] == run["event_count"]
        and log["telemetry_ticks"] == bundle["telemetry"]["samples"] > 0,
        "Incomplete verification of the recording")
    meta, scores = bundle["meta"], bundle["scores"]
    require(meta["agent_version"] == kit["VERSION"] and meta["build_profile"] == "release"
            and meta["agent_build_hash"] == checked["agent_build_hash"]
            and re.fullmatch(r"sha256:[0-9a-f]{64}", checked["agent_build_hash"])
            and scores["scoring_model"] == kit["MODEL"] and scores["uncalibrated"] is True,
            "Unexpected recording version or build")
    plan = run["modules"]
    names = [item["id"] for item in plan]
    require(run["state"] == "completed" and not run.get("stopped_because")
            and run["profile"] == scores["profile"] == "custom" and run["workload_profile"] == "endurance"
            and not run.get("comparability_not_recorded")
            and type(run["cycle_target_minutes"]) is int and run["cycle_target_minutes"] > 0
            and type(run["duration_ms"]) is int and run["duration_ms"] > 0
            and names and len(set(names)) == len(names) and set(names) <= UNITS.keys()
            and all(item == {"id": item["id"], "version": "4.0.0"} for item in plan),
            "Expected a completed Custom Endurance run with CPU and/or RAM")
    # Point to the first affected cycle even if the verdict also records a
    # problem. Never quote arbitrary warning text, module IDs or indices.
    for i, module in enumerate(bundle["modules"]):
        cycle, j = divmod(i, len(plan))
        require(type(module["cycle"]) is int and module["cycle"] == cycle and module["module"] == plan[j],
                "Incomplete cycle or unexpected module order")
        if module["status"] == "degraded":
            raise Refusal(f"Cycle {cycle} (zero-based) has a degraded {names[j]} result. "
                          "Inspect the module warnings in the original report.")
    # Some rc.3 CPU/RAM recordings predate the storage replay update.
    # Preserve both versions and require identical findings on replay.
    verdict = checked["verdict"]
    original = bundle["verdict"]
    missing = {CPU, RAM, "storage.mixed", "network.transfer", "web.static"} - set(names)
    require(original["validator_version"] in ("dbv/0.4.0", kit["VALIDATOR"])
            and replay["same"](verdict, dict(original, validator_version=kit["VALIDATOR"]))
            and verdict["state"] == "custom"
            and verdict["validator_version"] == kit["VALIDATOR"]
            and len(verdict["reasons"]) == 1 + len(missing) and "custom_profile" in verdict["reasons"]
            and all({"required_module_missing": {"module": m}} in verdict["reasons"] for m in missing),
            "Unexpected validation findings")
    cycles, remainder = divmod(len(bundle["modules"]), len(plan))
    require(cycles >= 2 and not remainder and evidence["contract_checked_modules"] == len(bundle["modules"])
            and evidence["sampled_metrics"] == sum(len(UNITS[m]) for m in names) * cycles
            and evidence["summary_only_metrics"] == 0 and all(evidence[k] == 0 for k in kit["GAPS"]),
            "Need at least two complete cycles with full metric evidence")
    return plan, cycles


def direction(key):
    return "lower_is_better" if key == "latency_random.single" else "higher_is_better"


def metric_samples(metric, name, ctx):
    key = metric["key"]
    samples = metric["samples"]
    require(key in UNITS[name] and metric["unit"] == UNITS[name][key]
            and metric["direction"] == direction(key)
            and len(samples) == 6 and metric["summary"]["n"] == 5, "Unexpected metric contract")
    for i, sample in enumerate(samples):
        require(sample["warmup"] is (i == 0) and type(sample["rep"]) is int
                and sample["rep"] == max(0, i-1)
                and all(type(x) in (int, float) and math.isfinite(x) and x > 0
                        for x in (sample["value"], sample["duration_ms"])), "Invalid sample or order")
    data = [s["value"] for s in samples[1:]]
    suffix = "iterations" if name == CPU else "passes"
    work = ctx["calibration"][f"{key}.{suffix}"]
    require(type(work) is int and work > 0 and math.isclose(metric["value"], median(data), rel_tol=1e-12),
            "Missing work calibration or inconsistent median")
    return data, work


def observations(bundle, checked):
    plan, cycles = validate(bundle, checked)
    values = defaultdict(list)
    for i, module in enumerate(bundle["modules"]):
        ctx, metrics = module["context"], module["metrics"]
        name = plan[i % len(plan)]["id"]
        require(module["status"] == "completed"
                and all(w["code"] == "informational" for w in module["warnings"])
                and ctx["target_rep_ms"] == 200 and ctx["calibration_policy"] == "confirm_threshold_v1"
                and ctx["sampling"] == dict(base_reps=5, max_reps=5, extended={}, stability_bound=None)
                and len(metrics) == len(UNITS[name]) and {m["key"] for m in metrics} == UNITS[name].keys(),
                "Incomplete cycle or unexpected workload settings")
        for metric in metrics:
            values[name + "/" + metric["key"]].append(metric_samples(metric, name, ctx))
    return cycles, values


def stats(ratios, starts, k, gap):
    peak = max(ratios)
    worst = starts[ratios.index(peak)]
    # Subtract one before taking the even median so two finite proportions
    # close to one do not lose the smaller of their low-order bits.
    pct = sorted((v - 1) * 100 for v in ratios)
    require(math.isfinite(pct[-1]) and math.isfinite(median(pct)), "Fold change is out of range")
    return {
        "median_pct": median(pct), "p95_pct": pct[(95 * len(pct) - 1) // 100], "max_pct": pct[-1],
        "above_pct": {str(t): sum(r > 1 + t / 100 for r in ratios) for t in LEVELS},
        "worst_left": [worst, worst + k - 1],
        "worst_right": [worst + k + gap, worst + 2 * k + gap - 1],
    }


def window(values, n, k, *, offset=0, gap=0, reps=5):
    step = 2 * k + gap
    starts = range(offset, n - step + 1, step)
    header = dict(cycles_per_window=k, offset=offset, gap=gap, repetitions=reps, pairs=len(starts),
                  skipped_prefix=min(n, offset), skipped_between=gap * len(starts),
                  unused_tail=max(0, n - offset - step * len(starts)))
    if not starts:
        return header
    worst = [1.] * len(starts)
    metrics = {}
    for key, data in sorted(values.items()):
        lower = key == RAM + "/latency_random.single"
        ratios = []
        worse = changed = above_changed = 0
        for i, start in enumerate(starts):
            left = data[start:start+k]
            right = data[start+k+gap:start+step]
            a, b = (median(median(row[:reps]) for row, _ in block) for block in (left, right))
            ratio = max(a, b) / min(a, b)
            ratios.append(ratio)
            worst[i] = max(worst[i], ratio)
            varies = any(w != left[0][1] for _, w in left + right)
            changed += varies
            if ratio > 1.03:
                above_changed += varies
                worse += (a < b) == lower
        result = stats(ratios, starts, k, gap)
        above = result["above_pct"]["3"]
        metrics[key] = dict(result, worse_above_3=worse, better_above_3=above - worse,
                            same_work=len(starts) - changed, varied_work=changed,
                            same_above_3=above - above_changed, varied_above_3=above_changed)
    return dict(header, any_metric=stats(worst, starts, k, gap), metrics=metrics)


def study(bundle, checked):
    n, values = observations(bundle, checked)
    views = [window(values, n, k, offset=o, gap=g) for k in LENGTHS for o, g in ((0, 0), (k, 0), (0, k))]
    views.extend(window(values, n, k, reps=r) for k in (1, 5) for r in (1, 3))
    return dict(schema="darcbench.cycle-windows/1", diagnostic_only=True, cycles=n,
                recorded_agent_sha256=checked["agent_build_hash"].removeprefix("sha256:"),
                original_validator=bundle["verdict"]["validator_version"],
                replay_validator=checked["verdict"]["validator_version"],
                duration_ms=bundle["run"]["duration_ms"], metrics=len(values), windows=views)


def count_text(hits, count):
    return f"{hits}/{count}" if count else "no pairs"


def table(report, metric=None):
    primary = [r for r in report["windows"] if r["repetitions"] == 5 and not r["gap"] and not r["offset"]]
    first = primary[0]
    require(metric is None or metric in first["metrics"],
            "Expected a module/metric present in this recording. Use --list-metrics.")
    print(f"{report['cycles']} cycles, {report['metrics']} metrics. Within one recording only.")
    print(f"Validator at recording {report['original_validator']}, at replay {report['replay_validator']}.")
    if report["recorded_agent_sha256"] != report["verifier_sha256"]:
        print("The recorded agent and the verifier have different build hashes.")
    print("Disjoint adjacent pairs, five measured repetitions per cycle.")
    print(metric or "Largest fold difference across metrics in each pair.")
    print("Cycles   Pairs   Median      p95      Max   Above 3%")
    for row in primary:
        k, count = row["cycles_per_window"], row["pairs"]
        if not count:
            print(f"{k:6}       0   Insufficient cycles")
            continue
        s = row["metrics"][metric] if metric else row["any_metric"]
        print(f"{k:6} {count:7} {s['median_pct']:7.2f}% {s['p95_pct']:7.2f}%"
              f" {s['max_pct']:7.2f}% {s['above_pct']['3']:10}")
    stats_one = first["metrics"][metric] if metric else first["any_metric"]
    a, b = stats_one["worst_left"][0], stats_one["worst_right"][0]
    if metric:
        print(f"Largest single-cycle difference at cycles {a} and {b} (zero-based).")
        same = count_text(stats_one["same_above_3"], stats_one["same_work"])
        varied = count_text(stats_one["varied_above_3"], stats_one["varied_work"])
        print(f"Above 3% with equal work {same}, with varied work {varied}.")
        print("Work selection itself can change with performance. Neither count explains the cause.")
    else:
        key = next(key for key, item in first["metrics"].items()
                   if item["worst_left"] == [a, a] and item["max_pct"] == stats_one["max_pct"])
        print(f"Largest single-cycle difference at cycles {a} and {b} (zero-based).")
        print(f"Inspect with --table --metric {key}")
    print("Windows can share operating conditions. No inference about independent runs.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", type=Path, required=True, help="trusted local verifier")
    parser.add_argument("--sha256", required=True, help="trusted verifier executable SHA-256")
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--table", action="store_true", help="brief summary instead of full JSON")
    output.add_argument("--list-metrics", action="store_true", help="verified keys, units and directions")
    parser.add_argument("--metric", metavar="MODULE/KEY", help="show one metric in the table")
    parser.add_argument("directory", type=Path, help="private directory with bundle.json and events.ndjson")
    args = parser.parse_args()
    if args.metric is not None and not args.table:
        parser.error("--metric requires --table")
    try:
        require(re.fullmatch("[a-f0-9]{64}", args.sha256), "Expected a lowercase SHA-256 digest")
        bundle, checked, inputs = kit["identify"](args.agent.absolute(), args.directory, args.sha256, 128, 256)
        if args.list_metrics:
            _, values = observations(bundle, checked)
            for metric in sorted(values):
                module, key = metric.split("/")
                print(metric, UNITS[module][key], direction(key), sep="\t")
            return
        report = study(bundle, checked)
        report["verifier_sha256"] = args.sha256
        report["inputs"] = inputs
        if args.table:
            table(report, args.metric)
        else:
            print(json.dumps(report, allow_nan=False, separators=(",", ":")))
    except Refusal as error:
        parser.exit(1, f"{error}\n")
    except (replay["kit"]["Stop"], OSError, ValueError, ArithmeticError, TypeError, KeyError,
            IndexError, AttributeError, RecursionError, subprocess.SubprocessError):
        parser.exit(1, "Could not verify and analyse this recording. Check the verifier, plan and input limits.\n")


if __name__ == "__main__":
    main()
