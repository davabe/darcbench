#!/usr/bin/env python3
"""Replay a private CPU and RAM study with the original trusted Linux executable.

Run in a separate, trusted kit. All inputs are local. No workloads, network
requests or writes to the study tree. Never execute helpers from a recording.
"""

import argparse
import calendar
import datetime
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import runpy
import stat
import subprocess
import tempfile

timing = runpy.run_path(str(Path(__file__).with_name("study-field-timing.py")))
kit = timing["kit"]
require = kit["require"]
MIB = 1 << 20
SECOND = 1_000_000_000


def finite(text):
    value = float(text)
    require(math.isfinite(value), "Non-finite JSON number")
    return value


def decode(data):
    return decode_text(data.decode("utf-8"))


def decode_text(text):
    return json.loads(text, object_pairs_hook=timing["unique"],
                      parse_constant=finite, parse_float=finite)


def same(left, right):
    # JSON distinguishes false from 0 and true from 1. Python equality does not.
    def encoded(item):
        return json.dumps(item, allow_nan=False, sort_keys=True)
    return encoded(left) == encoded(right)


def directory(path):
    require(stat.S_ISDIR(path.lstat().st_mode), "Expected directory without links")
    return path


def study_root(path):
    raw = path.absolute()
    for parent in reversed(raw.parents):
        directory(parent)
    directory(raw)
    return Path(os.path.abspath(raw))


def read(path, limit=MIB):
    require(stat.S_ISREG(path.lstat().st_mode), "Expected regular study file")
    with path.open("rb") as source:
        data = source.read(limit + 1)
    require(0 < len(data) <= limit, "Study file empty or above the review limit")
    return data


def utc_ns(text):
    """Keep all nine digits when checking the recorded rest between runs."""
    match = re.fullmatch(r"([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})"
                         r"(?:\.([0-9]{3}(?:[0-9]{3}){0,2}))?Z", text)
    require(match, "Unexpected UTC timestamp")
    base = datetime.datetime.fromisoformat(match[1])
    return calendar.timegm(base.timetuple()) * SECOND + int((match[2] or "").ljust(9, "0"))


def verify(binary, expected, files):
    # Snapshot the two files before verification. Analyse the same bytes that
    # the agent checked. No state, paths or executable names from the report.
    with tempfile.TemporaryDirectory(prefix="darcbench-check-") as tmp:
        work = Path(tmp)
        for name, data in files.items():
            (work / name).write_bytes(data)
        require(stat.S_ISREG(binary.lstat().st_mode) and kit["digest"](binary) == expected,
                "Agent digest mismatch")
        result = subprocess.run(
            [binary, "--home", work / "state", "--json", "verify", "bundle.json",
             "--events", "events.ndjson"],
            cwd=work, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            env={"HOME": tmp, "PATH": "/usr/bin:/bin", "LC_ALL": "C"}, timeout=120, check=True,
        )
        return decode(result.stdout)


def numbers(record, names):
    return all(type(record[k]) in (int, float) and math.isfinite(record[k]) for k in names)


def check_observer(folder, doctor, baseline):
    initial = decode(read(folder / "starting-temperatures.json"))
    coverage = doctor.get("cpu_core_coverage")
    counts = (initial["sensors"], initial["critical_limits"])
    require(all(type(v) is int for v in counts) and 0 <= counts[1] <= counts[0] and counts[0] > 0,
            "Invalid temperature channel counts")

    def check(item, starting=False):
        require(same((item["sensors"], item["critical_limits"]), counts)
                and same(item.get("cpu_core_coverage"), coverage)
                and numbers(item, ["max_c"]) and item["max_c"] > 0
                and (item["min_critical_margin_c"] is None) == (counts[1] == 0)
                and (not counts[1] or numbers(item, ["min_critical_margin_c"])),
                "Independent temperature coverage changed")
        kit["check_temperature"](item, baseline_c=baseline["cpu_temp_c"] if starting else None)

    check(initial, starting=True)
    elapsed = -1
    for line in read(folder / "temperatures.ndjson").splitlines():
        item = decode(line)
        require(numbers(item, ["seconds"]) and 0 <= item["seconds"] < kit["MAX_RUN_SECONDS"]
                and elapsed < item["seconds"], "Independent temperature sequence changed")
        elapsed = item["seconds"]
        check(item)
    require(elapsed >= 0, "Missing temperature observations")
    return counts, elapsed


def recording(args, folder, runs, seen):
    refs = decode(read(folder / "evidence.json"))
    name = refs["run"]
    require(re.fullmatch(r"run_[0-9a-f]{32}", name) and name not in seen,
            "Invalid or repeated run")
    seen.add(name)
    source = directory(runs / name)
    files = {key: read(source / key, 16 * MIB) for key in ("bundle.json", "events.ndjson")}
    hashes = {key: hashlib.sha256(data).hexdigest() for key, data in files.items()}
    require(refs["files"] == hashes, "Recording checksums differ")
    result = verify(args.binary, args.sha256, files)
    kit["verified"](result)
    saved = decode(read(folder / "verify.json"))
    # Absolute paths can differ after moving the study directory.
    for result_copy in (saved, result):
        result_copy.pop("path")
    require(same(result, saved), "Saved verification differs from current verification")
    bundle = decode(files["bundle.json"])
    require(bundle["run"]["run_id"] == name and
            same(bundle, decode(read(folder / "run.json", 16 * MIB))),
            "Run output differs from recording")
    events = files["events.ndjson"].splitlines()
    log = result["event_log"]
    require(result["agent_build_hash"] == "sha256:" + args.sha256
            and len(events) == log["events"] == bundle["run"]["event_count"] + 2
            and log["telemetry_ticks"] == bundle["telemetry"]["samples"],
            "Recording counts or agent digest differ")
    preflight, = (event for event in map(decode, events)
                  if event["type"] == "run.preflight.completed")
    return bundle, preflight, len(events)


def check_actions(folder, elapsed, duration):
    for action in ("inspect", "doctor", "run", "verify"):
        status = decode(read(folder / f"{action}.status.json"))
        require(type(status["exit"]) is int and status["exit"] == 0
                and numbers(status, ["seconds", "started_unix"]) and status["seconds"] > 0,
                "Missing or unsuccessful study command")
        if action == "run":
            require(elapsed < status["seconds"] < kit["MAX_RUN_SECONDS"]
                    and 0 < duration <= status["seconds"] * 1000,
                    "Inconsistent run or observer duration")


def review(args):
    root = study_root(args.directory)
    report = decode(read(root / "report.json", 4 * MIB))
    target = f"{platform.machine()}-unknown-linux-musl"
    require(report["schema"] == kit["SCHEMA"] and report["mode"] == "collect"
            and report["status"] == "complete" and report["module_versions"] == kit["MODULE_VERSIONS"]
            and report["version"] == kit["VERSION"] and report["target"] == target
            and report["agent_sha256"] == args.sha256 and report["commit"] == args.commit,
            "Need a complete current study matching the supplied build and commit")
    require(re.fullmatch(r"H[0-9]{2}|[a-f0-9]{12}", report["label"])
            and (args.label is None or args.label == report["label"]), "Study label mismatch")
    folders = [f"attempt-{i + 1:02d}" for i in range(kit["ATTEMPTS"])]
    require(sorted(path.name for path in root.iterdir() if path.name.startswith("attempt-")) == folders,
            "Expected exactly five attempts")
    runs = directory(directory(root / "state") / "runs")
    baseline = identities = finish = None
    seen, recorded, rebuilt = set(), set(), []
    events = ticks = gaps = 0
    rests = []
    for number, name in enumerate(folders, 1):
        folder = directory(root / name)
        try:
            inspect = decode(read(folder / "inspect.json", 4 * MIB))
            doctor = decode(read(folder / "doctor.json", 4 * MIB))
            kit["check_build"](doctor, args.sha256, target)
            scope = kit["admit"](inspect, doctor, baseline)
            if baseline is None:
                baseline = doctor
            counts, last = check_observer(folder, doctor, baseline)
            bundle, signed, total = recording(args, folder, runs, seen)
            run = bundle["run"]
            check_actions(folder, last, run["duration_ms"])
            kit["check_preflight"](signed)
            kit["check_signed_thermals"](doctor, signed, bundle)
            require(kit["check_machine"](bundle["environment"]) == scope == report["scope"]
                    and same(doctor["effective_cpus"], report["workers"]), "Study scope changed")
            row, fingerprints = kit["analyse"](bundle, doctor, args.sha256, target)
            require(run["events_digest"] not in recorded, "Repeated event recording")
            recorded.add(run["events_digest"])
            current = (bundle["signature"]["public_key"], run["environment_digest"], fingerprints, counts)
            if identities is None:
                identities = current
            require(identities == current, "Signer, inventory, comparison or sensor coverage changed")
            start, end = utc_ns(run["started_at"]), utc_ns(run["finished_at"])
            require(start < end, "Signed timestamps out of order")
            if finish is not None:
                rests.append(start - finish)
                require(rests[-1] >= kit["IDLE_SECONDS"] * SECOND,
                        "Signed timestamps do not establish the required rest")
            finish = end
            require(same(row, decode(read(folder / "analysis.json"))),
                    "Analysis differs from the recording")
            rebuilt.append(row)
            events += total
            ticks += bundle["telemetry"]["samples"]
            gaps += int(bool(run.get("guards_not_enforced")))
        except kit["Stop"] as exc:
            raise kit["Stop"](f"Attempt {number}. {exc}") from exc
    require(seen == {p.name for p in runs.iterdir() if p.name.startswith("run_")},
            "Unaccounted recording")
    require(same(rebuilt, report["runs"]) and same(kit["summarise"](rebuilt), report["summary"]),
            "Report rows, order or summary differ from the five recordings")
    rows = [item for row in rebuilt for item in row["metrics"].values()]
    return report, {
        "schema": "darcbench.field-check/1", "runs": len(seen), "metric_series": len(rows),
        "measured": sum(item["n"] for item in rows), "warmups": 2 * len(rows),
        "extensions": sum(item["n"] == 14 for item in rows), "events": events,
        "telemetry_ticks": ticks, "shortest_recorded_rest_seconds": min(rests) // SECOND,
        "degraded_modules": sum(flag["status"] == "degraded" for row in rebuilt
                                for flag in row["flags"].values()),
        "runs_with_guard_gaps": gaps, "scope": report["scope"], "same_signer": True,
        "report_recomputed": True, "report_signed": False, "scoring_calibrated": False,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="Complete private study directory")
    parser.add_argument("--binary", type=Path, default=Path(__file__).with_name("darcbench"))
    parser.add_argument("--sha256", required=True, help="Agent SHA-256 from a trusted source")
    parser.add_argument("--commit", required=True, help="Expected commit from the reviewed handoff")
    parser.add_argument("--label", help="Optional expected private study alias")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--json", action="store_true", help="Print aggregate check counts")
    mode.add_argument("--drift", action="store_true", help="Include the private ordered review")
    mode.add_argument("--review", action="store_true", help="Include the private sensitivity review")
    args = parser.parse_args()
    if not re.fullmatch("[a-f0-9]{40}", args.commit) or not re.fullmatch("[a-f0-9]{64}", args.sha256):
        parser.error("Expected lowercase full commit and agent SHA-256")
    if platform.system() != "Linux" or platform.machine() not in {"x86_64", "aarch64"}:
        parser.error("Requires Linux with the original agent architecture")
    if os.geteuid() == 0:
        parser.error("Run as a regular user")
    args.binary = args.binary.absolute()
    os.umask(0o077)
    try:
        report, checks = review(args)
        detail = ""
        if args.drift:
            detail = timing["drift"](report)
        elif args.review:
            detail = timing["review"](report)
    except kit["Stop"] as exc:
        parser.error(str(exc))
    except (KeyError, IndexError, ValueError, TypeError, AttributeError, OSError, ArithmeticError,
            RecursionError, subprocess.SubprocessError):
        parser.error("Cannot verify the complete private study with this agent")
    if args.json:
        print(json.dumps(checks, indent=2, allow_nan=False))
        return
    print(f"Verified {checks['runs']} signed recordings from one key. "
          f"Recomputed {checks['metric_series']} series and the report.")
    print(f"Measured {checks['measured']} repetitions plus {checks['warmups']} warm-ups. "
          f"{checks['extensions']} series extended.")
    print(f"Scope {checks['scope']}. Degraded modules {checks['degraded_modules']}. "
          f"Runs with guard gaps {checks['runs_with_guard_gaps']}.")
    print("The report is unsigned. The key, physical host and wall clock need independent review.")
    if detail:
        print()
        print(detail)


if __name__ == "__main__":
    main()
