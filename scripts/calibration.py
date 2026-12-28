#!/usr/bin/env python3
"""Screen a private DARC-REF-1 campaign. Only the agent's offline verifier runs."""

import argparse
import csv
from datetime import datetime, timedelta
import hashlib
import json
import math
from pathlib import Path
import re
from statistics import mean, median, stdev
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
VERSION = "0.3.0-rc.3"
MODEL = "dbs/0.3.0-dev"
VALIDATOR = "dbv/0.4.0"
LIMIT = 0.05
REPEATS = 10
GAPS = """
unknown_contract_modules missing_comparability_records changed_comparability_modules
cpu_allocation_gaps system_inventory_gaps unresolved_storage_targets
undersampled_storage_tails unresolved_storage_tails unresolved_cache_latencies
unresolved_network_paths empty_web_capacity_windows unresolved_web_latencies
incomplete_modules unattempted_modules
""".split()


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def contracts():
    fixtures = ROOT / "crates/darcbench-scoring/tests/fixtures"
    current = json.loads((fixtures / "dbs-0.3.0-dev.json").read_text())
    previous = json.loads((fixtures / "dbs-0.2.0-dev.json").read_text())
    require(current["version"] == MODEL and current["parameters_from"] == previous["model"]["version"],
            "scoring contract changed")
    points = previous["model"]["reference"]["points"]
    manifests = [json.loads(p.read_text()) for p in (ROOT / "benchmarks").glob("*/*.json")]
    versions = {m["id"]: m["version"] for m in manifests}
    keys = {m["id"] + "/" + key for m in manifests for key in m["metrics"]}
    require(len(versions) == 11 and len(keys) == 91 and len(points) == 80
            and set(points) <= keys,
            "incomplete module or scoring contracts")
    return versions, keys, points


def manifest(path):
    hosts, vendors, seen = {}, {}, set()
    root = path.resolve().parent
    with path.open(encoding="utf-8", newline="") as source:
        rows = csv.reader(source, strict=True)
        require(next(rows, []) == ["host", "vendor", "directory"], "wrong CSV header")
        for host, vendor, directory in rows:
            require(all(re.fullmatch("[a-z][a-z0-9_-]{0,31}", s) for s in (host, vendor)),
                    "invalid host or vendor alias")
            require(vendors.setdefault(host, vendor) == vendor, "host changed vendors")
            folder = (root / directory).resolve(strict=True)
            require(not Path(directory).is_absolute() and folder.is_relative_to(root)
                    and folder.is_dir() and folder not in seen, "invalid or duplicate directory")
            seen.add(folder)
            hosts.setdefault(host, []).append(folder)
    require(len(hosts) >= 3 and len(set(vendors.values())) >= 2, "need 3+ hosts and 2+ vendors")
    require(all(len(runs) == REPEATS for runs in hosts.values()), "need exactly ten runs per host")
    return hosts, vendors


def verify(agent, folder):
    # The bytes analysed below must be the same ones the agent verified.
    source, events = folder / "bundle.json", folder / "events.ndjson"
    for file in (source, events):
        require(file.is_file() and not file.is_symlink(), "missing or linked run artifact")
    raw = source.read_bytes()
    with tempfile.TemporaryDirectory() as tmp:
        snapshot = Path(tmp) / "bundle.json"
        snapshot.write_bytes(raw)
        command = [agent, "--json", "verify", snapshot, "--events", events]
        result = subprocess.run(command, check=True, capture_output=True, timeout=120)
    return json.loads(raw), json.loads(result.stdout)


def measurements(bundle, checked, sha256, versions, catalog, points):
    evidence, log = checked["evidence"], checked["event_log"]
    require(all(x is True for x in (
        checked["signature_valid"], checked["scores_recomputed_match"],
        checked["score_card_matched"], log["consistent"], log["telemetry_recomputed"],
        evidence["consistent"],
    )) and checked["verdict"]["state"] == "self_reported", "verification or verdict failed")
    require(bundle["verdict"]["validator_version"] == checked["verdict"]["validator_version"] == VALIDATOR
            and bundle["verdict"]["state"] == "local", "unexpected original verdict or validator")
    require(evidence["contract_checked_modules"] == len(versions)
            and all(evidence[k] == 0 for k in GAPS), "incomplete verification evidence")
    meta, run, scores = bundle["meta"], bundle["run"], bundle["scores"]
    require(meta["agent_version"] == VERSION and meta["build_profile"] == "release"
            and meta["build_target"] == "x86_64-unknown-linux-musl"
            and meta["agent_build_hash"] == "sha256:" + sha256, "unexpected release build")
    require(bundle["environment"]["platform"]["scope"] == "bare_metal", "wrong execution scope")
    require(run["profile"] == run["workload_profile"] == "deep" and run["state"] == "completed"
            and not run.get("comparability_not_recorded") and not run.get("stopped_because")
            and scores["reference_profile"] == "DARC-REF-1" and scores["scoring_model"] == MODEL
            and scores["uncalibrated"] is True and scores["total_is_standard"] is True,
            "wrong plan, coverage or model")
    require(run["modules"] == [m["module"] for m in bundle["modules"]]
            and len(run["modules"]) == len(versions)
            and {m["id"]: m["version"] for m in run["modules"]} == versions, "wrong workloads")
    fingerprints, values, units, measured = {}, {}, {}, set()
    for module in bundle["modules"]:
        name = module["module"]["id"]
        require(module["status"] == "completed" and module["cycle"] == 0, "incomplete module")
        fingerprints[name] = module["context"]["darcbench.comparability"]["fingerprint"]
        for metric in module["metrics"]:
            key = name + "/" + metric["key"]
            require(key in catalog and key not in measured, "uncatalogued or duplicate metric")
            measured.add(key)
            if key not in points:
                continue
            value = metric["value"]
            require(metric["direction"] == points[key]["direction"]
                    and metric["unit"] and metric["summary"]["n"] > 0
                    and value == metric["summary"]["median"] and type(value) in (int, float)
                    and math.isfinite(value) and value > 0, f"invalid anchor {key}")
            values[key], units[key] = value, metric["unit"]
    require(values.keys() == points.keys(), "missing reference metrics")
    require(evidence["sampled_metrics"] + evidence["summary_only_metrics"] == len(measured),
            "metric coverage mismatch")
    return fingerprints, values, units, measured


def cv(values):
    return stdev(values) / mean(values)


def analyse(hosts, vendors, sha256, load):
    versions, catalog, points = contracts()
    seen, fingerprints, series, coverage, units = set(), {}, {}, {}, {}
    for host, folders in sorted(hosts.items()):
        series[host] = {key: [] for key in points}
        previous, environment = None, None
        for index, folder in enumerate(folders, 1):
            try:
                bundle, result = load(folder)
                facts, values, labels, measured = measurements(
                    bundle, result, sha256, versions, catalog, points)
                run = bundle["run"]
                ids = {result["digest"], run["run_id"], run["events_digest"]}
                require(all(ids) and len(ids) == 3 and not seen.intersection(ids),
                        "duplicate run or digest")
                seen.update(ids)
                start, finish = (datetime.fromisoformat(run[k]) for k in ("started_at", "finished_at"))
                require(start.tzinfo and finish.tzinfo and start < finish and
                        (previous is None or start - previous >= timedelta(minutes=30)),
                        "invalid timestamps, run order or idle gap")
                previous = finish
                require(run["environment_digest"]
                        and (environment is None or environment == run["environment_digest"]),
                        "environment changed on host")
                environment = run["environment_digest"]
                require(all(facts.values()) and fingerprints.setdefault(host, facts) == facts,
                        "workload changed on host")
                require(not units or units == labels, "anchor units changed")
                units = labels
                for key, value in values.items():
                    series[host][key].append(value)
                for key in measured:
                    coverage[key] = coverage.get(key, 0) + 1
            except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as error:
                raise ValueError(f"{host}, run {index}: {error}") from error

    rows, rejected = {}, []
    for key in sorted(points):
        medians = {h: median(data[key]) for h, data in series.items()}
        variation = cv(medians.values())
        if variation > LIMIT:
            rejected.append(key)
        rows[key] = {
            "unit": units[key], "host_medians": medians,
            "within_host_cv": {h: cv(data[key]) for h, data in series.items()},
            "between_host_cv": variation, "median_of_medians": median(medians.values()),
            "passes_cv": variation <= LIMIT, "diagnostic": points[key]["category"] == "network",
        }
    return {
        "manual_review_required": True, "agent_sha256": sha256, "model": MODEL, "validator": VALIDATOR,
        "vendors_by_host": vendors, "runs": len(hosts) * REPEATS, "cv_limit": LIMIT,
        "different_fingerprints_across_hosts": sorted(
            k for k in versions if len({facts[k] for facts in fingerprints.values()}) > 1),
        "coverage": {key: coverage.get(key, 0) for key in sorted(catalog)},
        "rejected_by_cv": rejected, "anchors": rows,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--agent", type=Path, required=True)
    parser.add_argument("--sha256", required=True, help="trusted release executable digest")
    args = parser.parse_args()
    try:
        hosts, vendors = manifest(args.manifest)
        agent = args.agent.resolve(strict=True)
        require(hashlib.sha256(agent.read_bytes()).hexdigest() == args.sha256, "agent hash mismatch")
        report = analyse(hosts, vendors, args.sha256, lambda folder: verify(agent, folder))
        print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))
        return 1 if report["rejected_by_cv"] else 0
    except (csv.Error, OSError, ValueError, TypeError, KeyError, ArithmeticError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
