#!/usr/bin/env python3
"""Screen a private DARC-REF-1 campaign. Only the agent's offline verifier runs."""

import argparse
from collections import Counter
import csv
import json
import math
import os
from pathlib import Path
import re
import runpy
from statistics import mean, median, stdev
import subprocess

ROOT = Path(__file__).resolve().parents[1]
recording = runpy.run_path(str(Path(__file__).with_name("recording.py")))
replay = recording["replay"]
verify = recording["verify"]
Refusal, require = recording["Refusal"], recording["require"]
reference = runpy.run_path(str(Path(__file__).with_name("check-reference.py")))
EVIDENCE_ERRORS = (
    replay["kit"]["Stop"], ValueError, ArithmeticError, TypeError, AttributeError,
    KeyError, IndexError, OSError, RuntimeError, subprocess.SubprocessError,
)
REST = 30 * 60 * replay["SECOND"]
VERSION, MODEL = recording["VERSION"], recording["MODEL"]
VALIDATOR, GAPS = recording["VALIDATOR"], recording["GAPS"]
LIMIT = 0.05
REPEATS = 10


def eligibility(hosts, vendors):
    require(hosts.keys() == vendors.keys() and len(hosts) >= 3 and len(set(vendors.values())) >= 2,
            "need 3+ hosts and 2+ vendors")
    require(all(len(runs) == REPEATS for runs in hosts.values()), "need exactly ten runs per host")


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
    eligibility(hosts, vendors)
    return hosts, vendors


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
            and meta["agent_build_hash"] == checked["agent_build_hash"] == "sha256:" + sha256,
            "unexpected release build")
    require(bundle["environment"]["platform"]["scope"] == "bare_metal", "wrong execution scope")
    require(run["profile"] == run["workload_profile"] == "deep" and run["state"] == "completed"
            and not run.get("comparability_not_recorded") and not run.get("stopped_because")
            and scores["reference_profile"] == "DARC-REF-1" and scores["scoring_model"] == MODEL
            and scores["uncalibrated"] is True and scores["total_is_standard"] is True,
            "wrong plan, coverage or model")
    require(run["modules"] == [m["module"] for m in bundle["modules"]]
            and len(run["modules"]) == len(versions)
            and {m["id"]: m["version"] for m in run["modules"]} == versions, "wrong workloads")
    screening = reference["screen"](bundle["environment"], bundle["modules"])
    require(not screening["conflicts"],
            "reference mismatch in " + ", ".join(screening["conflicts"]))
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
    return fingerprints, values, units, measured, screening


def cv(values):
    return stdev(values) / mean(values)


def omit_one_run_cv(series):
    """Diagnostic only. Drop one reading in the entire campaign, keeping all hosts."""
    centers = {host: median(row) for host, row in series.items()}
    passed = cv(centers.values()) <= LIMIT
    variations, changed = [], {}
    for host, row in series.items():
        # After one deletion the nine-run median is the fifth or sixth
        # original order statistic. Compute each possible CV only once.
        low, high = sorted(row)[REPEATS // 2 - 1:REPEATS // 2 + 1]
        choices = {}
        for value in (low, high):
            if value not in choices:
                replacements = {**centers, host: value}
                choices[value] = cv(replacements.values())
        for i, value in enumerate(row, 1):
            alternative = choices[high if value <= low else low]
            variations.append(alternative)
            if (alternative <= LIMIT) != passed:
                changed.setdefault(host, []).append(i)
    return {
        "checks": len(variations), "range": [min(variations), max(variations)],
        "changed": sum(map(len, changed.values())), "changed_runs": changed,
    }


def sensitivity(series):
    """Exact median bounds. Preserve all original readings for the primary estimate."""
    centers = sorted(median(row) for row in series.values())
    # With ten ordered values, deleting one leaves either the fifth or
    # sixth as the median. The outer median is monotone in each input.
    ordered = [sorted(row) for row in series.values()]
    mid = REPEATS // 2
    return {
        "omit_one_run_per_host": [median(row[i] for row in ordered) for i in (mid - 1, mid)],
        "omit_one_run_cv": omit_one_run_cv(series),
        "omit_one_host": [median(centers[:-1]), median(centers[1:])],
        "late_over_early": {host: median(row[mid:]) / median(row[:mid]) for host, row in series.items()},
    }


def vendor_sensitivity(medians, vendors):
    """Compare two ways of grouping the same host medians. Keep the original CV test."""
    groups = {}
    for host, value in medians.items():
        groups.setdefault(vendors[host], []).append(value)
    per_vendor = {vendor: median(values) for vendor, values in groups.items()}
    # Retain one vote per remaining host when omitting a provider. Even one
    # remaining host has a median. It cannot supply a between-host CV.
    without = {
        vendor: median(v for h, v in medians.items() if vendors[h] != vendor)
        for vendor in groups
    }
    return {
        "median_by_vendor": per_vendor,
        "median_of_vendor_medians": median(per_vendor.values()),
        "median_without_vendor": without,
    }


def analyse(hosts, vendors, sha256, load):
    eligibility(hosts, vendors)
    versions, catalog, points = contracts()
    review = {}
    seen, fingerprints, series, coverage, units = set(), {}, {}, {}, {}
    for host, folders in sorted(hosts.items()):
        series[host] = {key: [] for key in points}
        previous, environment = None, None
        review[host] = counts = {"unconfirmed": {}, "runs_with_guard_gaps": 0,
                                 "runs_reporting_md_mismatches": 0}
        rests = []
        for index, folder in enumerate(folders, 1):
            try:
                bundle, result = load(folder)
                facts, values, labels, measured, screening = measurements(
                    bundle, result, sha256, versions, catalog, points)
                run = bundle["run"]
                ids = {result["digest"], run["run_id"], run["events_digest"]}
                require(all(ids) and len(ids) == 3 and not seen.intersection(ids),
                        "duplicate run or digest")
                seen.update(ids)
                start, finish = (replay["utc_ns"](run[k]) for k in ("started_at", "finished_at"))
                require(start < finish and (previous is None or start - previous >= REST),
                        "invalid timestamps, run order or idle gap")
                if previous is not None:
                    rests.append(start - previous)
                previous = finish
                counts["runs_with_guard_gaps"] += int(bool(run.get("guards_not_enforced")))
                counts["runs_reporting_md_mismatches"] += int(screening["md_mismatch_reported"])
                for key in screening["unconfirmed"]:
                    counts["unconfirmed"][key] = counts["unconfirmed"].get(key, 0) + 1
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
            except Refusal as error:
                raise Refusal(f"{host}, run {index}: {error}") from None
            except EVIDENCE_ERRORS:
                raise Refusal(f"{host}, run {index}: malformed or unverified evidence") from None
        counts["shortest_recorded_rest_seconds"] = min(rests) // replay["SECOND"]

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
            "sensitivity": {
                **sensitivity({h: data[key] for h, data in series.items()}),
                "vendor": vendor_sensitivity(medians, vendors),
            },
            "passes_cv": variation <= LIMIT, "diagnostic": points[key]["category"] == "network",
        }
    return {
        "manual_review_required": True, "agent_sha256": sha256, "model": MODEL, "validator": VALIDATOR,
        "vendors_by_host": vendors, "hosts_per_vendor": dict(Counter(vendors.values())),
        "runs": len(hosts) * REPEATS, "cv_limit": LIMIT,
        "reference_review_by_host": review,
        "different_fingerprints_across_hosts": sorted(
            k for k in versions if len({facts[k] for facts in fingerprints.values()}) > 1),
        "coverage": {key: coverage.get(key, 0) for key in sorted(catalog)},
        "sensitive_to_one_run": [key for key, row in rows.items()
                                 if row["sensitivity"]["omit_one_run_cv"]["changed"]],
        "rejected_by_cv": rejected, "anchors": rows,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--agent", type=Path, required=True)
    parser.add_argument("--sha256", required=True, help="trusted release executable digest")
    parser.add_argument("--input-receipts", action="store_true",
                        help="include sizes and SHA-256 of the verified private file pairs")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        hosts, vendors = manifest(args.manifest)
        agent = args.agent.resolve(strict=True)
        require(replay["kit"]["digest"](agent) == args.sha256, "agent hash mismatch")
        inputs = {}

        def load(folder):
            if not args.input_receipts:
                return verify(agent, folder, args.sha256)
            bundle, result, receipts = recording["identify"](agent, folder, args.sha256, 64, 64)
            inputs[folder] = receipts
            return bundle, result

        report = analyse(hosts, vendors, args.sha256, load)
        if args.input_receipts:
            report["input_receipts"] = {
                host: [inputs[folder] for folder in folders] for host, folders in hosts.items()
            }
        print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))
        return 1 if report["rejected_by_cv"] else 0
    except Refusal as error:
        parser.error(str(error))
    except (csv.Error, *EVIDENCE_ERRORS):
        parser.error("Cannot read the campaign or produce a finite report")


if __name__ == "__main__":
    raise SystemExit(main())
