#!/usr/bin/env python3
"""Replay the August network evidence offline. No transfer, imputation or score edits."""

import argparse
import hashlib
import json
import math
from pathlib import Path
import statistics
import subprocess

CORPUS = Path(__file__).resolve().parents[1] / "corpus/2026-08"


def check(condition, detail):
    if not condition:
        raise ValueError(detail)


def analyse(path, agent):
    raw = path.read_bytes()
    b = json.loads(raw)
    verified = json.loads(subprocess.check_output(
        [agent, "verify", "--json", str(path)], timeout=60,
    ))
    check(verified["signature_valid"] and verified["scores_recomputed_match"]
          and verified["evidence"]["consistent"], path.name)
    check(b["run"]["run_id"] == path.stem and b["scores"]["scoring_model"] == "dbs/0.1.0-dev",
          path.name)
    result = {"run": path.stem, "sha256": hashlib.sha256(raw).hexdigest(), "downloads": []}
    modules = [m for m in b["modules"] if m["module"]["id"] == "network.transfer"]
    if b["run"]["profile"] == "quick":
        check(not modules, "unexpected Quick network transfer")
        return result
    check(b["run"]["profile"] == "deep" and len(modules) == 1, "unexpected module coverage")
    module = modules[0]
    check(module["module"]["version"] == "1.0.0", "unexpected network contract")
    net = b["environment"]["network"]
    speeds = [n["speed_mbps"] for n in net["interfaces"] if n["name"] == net["primary_interface"]]
    check(len(speeds) == 1 and speeds[0] and speeds[0] > 0, "missing interface hint")
    result["inventory_mbps"] = speeds[0]
    transfer = module["context"]["transfer"]
    for key, streams in [("download.single", 1), ("download.multi", transfer["parallel_streams"])]:
        metric, = [m for m in module["metrics"] if m["key"] == key]
        check(metric["unit"] == "Mbit/s", key)
        # Keep every measured repetition, including any flagged outliers.
        samples = [s for s in metric["samples"] if not s["warmup"]]
        rates = [s["value"] for s in samples]
        check(len(samples) == 11 and all(math.isfinite(r) and r > 0 for r in rates), key)
        check(math.isclose(statistics.median(rates), metric["value"], rel_tol=1e-12), key)
        # A sensitivity calculation with the request target. Version 1 did
        # not preserve the delivered bytes or timing of individual streams.
        target = transfer["download_bytes_per_stream"] * streams
        hypothetical = [target * 8 / (1000 * s["duration_ms"]) for s in samples]
        result["downloads"].append({
            "key": key, "n": len(samples), "target_bytes": target,
            "above_hint": sum(r > speeds[0] for r in rates),
            "min_mbps": min(rates), "median_mbps": statistics.median(rates), "max_mbps": max(rates),
            "target_over_attempt_median_mbps": statistics.median(hypothetical),
            "target_over_attempt_max_mbps": max(hypothetical),
        })
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", required=True, type=Path)
    args = parser.parse_args()
    rows = [analyse(p, args.agent.resolve(strict=True)) for p in sorted(CORPUS.glob("*.json"))]
    check(len(rows) == 6 and sum(bool(row["downloads"]) for row in rows) == 3, "incomplete corpus")
    print(json.dumps(rows, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
