#!/usr/bin/env python3
"""Offline CPU and RAM field study on one idle physical Linux server."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import signal
import stat
import statistics
import subprocess
import sys
import time
from typing import NamedTuple

VERSION = "0.3.0-rc.1"
MODEL = "dbs/0.2.0-dev"
WORKLOADS = {"cpu.mixed": ("1.2.1", 10), "memory.bandwidth": ("4.0.0", 13)}
PLAN = ["--profile", "standard", "--modules", ",".join(WORKLOADS)]
SHAPE = ("single_bytes", "multi_bytes_per_thread", "cache_bytes", "peak_alloc_bytes")
ATTEMPTS = 5
IDLE_SECONDS = 1800
MIN_FREE = 3 << 30
# These are additional limits for this supervised field protocol.
MAX_RUN_SECONDS = 900
MAX_C = 85


class Stop(Exception):
    """An incomplete study remains available for inspection."""


def require(condition, reason):
    if not condition:
        raise Stop(reason)


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def document(path, data):
    with path.open("x", encoding="utf-8") as output:
        json.dump(data, output, indent=2, allow_nan=False)
        output.write("\n")


def check_preflight(preflight):
    require(preflight["passed"] is True and preflight["risk"] == "heavy_load",
            "Preflight refusal or unexpected risk")
    for key in ("estimated_network_bytes", "estimated_bytes_written", "estimated_write_volume_bytes"):
        require(preflight[key] == 0, "Unexpected network or storage workload")
    for finding in preflight["findings"]:
        code = finding["check"]
        require(not finding["blocking"] and finding["severity"] != "error", "Blocking finding")
        require(code not in {"system.production", "system.listener_coverage", "system.load",
                             "cpu.thermal", "memory.swap"}, "Review host safety")
        if finding["severity"] != "info":
            require(code in {"cpu.governor", "memory.allocation", "environment.load_ceiling"},
                    "Review preflight warnings")


def check_machine(inventory):
    system = inventory["platform"]
    require(not system["running_as_root"], "Use a non-root account")
    require(system["scope"] in {"bare_metal", "unknown"}, "This study excludes guests")
    require(inventory["software"]["production_likelihood"] == "unlikely",
            "Potential production services")
    # The operator separately confirms a dedicated physical host. Preserve
    # an unknown firmware classification throughout the report.
    return system["scope"]


def admit(inspect, doctor, baseline):
    require(inspect["redacted"] is True, "Expected redacted inspection")
    scope = check_machine(inspect["inventory"])
    require(doctor["agent_version"] == VERSION and doctor["ui_bundled"] is True
            and doctor["scoring_model"] == MODEL and doctor["scoring_calibrated"] is False,
            "Wrong distribution")
    require(doctor["profile"] == "custom" and doctor["workload_profile"] == "standard"
            and doctor["modules"] == list(WORKLOADS), "Wrong study plan")
    check_preflight(doctor["preflight"])
    workers = doctor["effective_cpus"]
    require(0 < workers == doctor["worker_limit"] == doctor["affinity_cpus"]
            == doctor["proc_stat_cpus"] == doctor["memory_plan"]["threads"],
            "CPU visibility or allocation differs")
    require(doctor["cgroup_cpu_quota"] is None, "CPU quota in effect")
    temperature = doctor["cpu_temp_c"]
    require(temperature is not None and 0 < temperature < MAX_C - 5,
            "Missing or high starting CPU temperature")
    margin = doctor["cpu_critical_margin_c"]
    require(margin is None or margin > 10, "Insufficient starting thermal margin")
    # A missing domain prevents signing the memory comparability record.
    # Discover that before putting a load on the first host.
    domains = doctor["memory_plan"].get("cache_domains")
    require(isinstance(domains, dict) and all(domains.get(k) for k in ("l2", "last_level")),
            "Cache domain coverage is incomplete")
    if baseline is not None:
        require(temperature <= baseline["cpu_temp_c"] + 5, "Host has not cooled down")
        require(workers == baseline["effective_cpus"], "Worker count changed")
        require(domains == baseline["memory_plan"]["cache_domains"], "Cache domains changed")
        # The free-memory budget changes naturally. Compare actual allocation.
        for key in SHAPE:
            require(doctor["memory_plan"][key] == baseline["memory_plan"][key],
                    "Working set changed")
    return scope


class Sensor(NamedTuple):
    path: Path
    identity: tuple[tuple[Path, str], ...]
    critical_mc: int | None


def optional_read(path):
    try:
        return path.read_text().strip()
    except FileNotFoundError:
        return None


def critical_limit(path):
    raw = optional_read(path.with_name(path.name.removesuffix("input") + "crit"))
    if raw is None:
        return None
    require(raw.isdecimal() and 40_000 <= int(raw) <= 150_000, "Invalid CPU critical limit")
    return int(raw)


def monitors(root=Path("/sys/class")):
    """Freeze the identity of each CPU sensor and its initial critical limit."""
    sensors = []
    for folder in sorted((root / "hwmon").glob("hwmon*")):
        name = folder / "name"
        driver = optional_read(name)
        if driver not in {"coretemp", "k10temp", "zenpower"}:
            continue
        for label in sorted(folder.glob("temp*_label")):
            sensor = label.read_text().strip()
            if ((driver == "coretemp" and label.name == "temp1_label"
                 and re.fullmatch(r"Package id [0-9]+", sensor))
                    or (driver == "k10temp" and label.name == "temp2_label" and sensor == "Tdie")
                    or (driver == "zenpower" and sensor == "Tdie")):
                path = label.with_name(label.name.removesuffix("label") + "input")
                sensors.append(Sensor(path, ((name, driver), (label, sensor)), critical_limit(path)))
    for zone in sorted((root / "thermal").glob("thermal_zone*")):
        kind = zone / "type"
        value = kind.read_text().strip()
        if re.search("cpu|pkg|x86|soc", value, re.I):
            sensors.append(Sensor(zone / "temp", ((kind, value),), None))
    require(sensors, "Independent CPU temperature observation unavailable")
    return sensors


def observe(sensors):
    peak, margins = 0, []
    for path, identity, critical in sensors:
        # Linux can reuse hwmon and thermal zone numbers after device removal.
        for source, expected in identity:
            require(source.read_text().strip() == expected, "CPU sensor identity changed")
        value = int(path.read_text())
        require(value > 0, "Lost CPU temperature reading")
        if path.name.endswith("_input"):
            prefix = path.name.removesuffix("input")
            for suffix, expected in (("fault", "0"), ("enable", "1")):
                flag = optional_read(path.with_name(prefix + suffix))
                require(flag is None or flag == expected, "CPU sensor disabled or faulty")
            require(critical_limit(path) == critical, "CPU critical limit changed")
            if critical is not None:
                margins.append(critical - value)
        peak = max(peak, value)
    require(peak, "Independent CPU temperature observation unavailable")
    return {"max_c": peak / 1000, "min_critical_margin_c": min(margins) / 1000 if margins else None,
            "sensors": len(sensors), "critical_limits": len(margins)}


def check_temperature(reading, *, baseline_c=None):
    starting = baseline_c is not None
    limit, margin = (MAX_C - 5, 10) if starting else (MAX_C, 5)
    require(reading["max_c"] < limit, "Study temperature limit reached")
    headroom = reading["min_critical_margin_c"]
    require(headroom is None or headroom > margin, "Insufficient CPU thermal margin")
    if starting:
        require(reading["max_c"] <= baseline_c + 5, "Host has not cooled down")


def interrupt(process):
    # Let the agent write the terminal events and sign a cancelled run.
    if process.poll() is not None:
        return
    try:
        process.send_signal(signal.SIGINT)
        process.wait(timeout=90)
    except (KeyboardInterrupt, subprocess.TimeoutExpired):
        process.kill()
        process.wait()


def invoke(binary, folder, action, arguments=(), sensors=None):
    command = [binary, "--home", folder.parent / "state", "--json", action, *arguments]
    started = time.monotonic()
    status = {"started_unix": time.time(), "exit": None}
    dest = folder / f"{action}.json"
    try:
        # Never inherit proxy credentials, tokens or an ambient DARCBENCH_HOME.
        with dest.open("xb") as stdout, (folder / f"{action}.stderr").open("xb") as stderr:
            process = subprocess.Popen(
                command, cwd=folder, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                env={"HOME": str(folder.parent), "PATH": "/usr/bin:/bin", "LC_ALL": "C"},
                start_new_session=True,
            )
            try:
                if action == "run":
                    with (folder / "temperatures.ndjson").open("x", encoding="utf-8") as output:
                        while process.poll() is None:
                            elapsed = time.monotonic() - started
                            require(elapsed < MAX_RUN_SECONDS, "Study wall time limit reached")
                            reading = observe(sensors)
                            print(json.dumps({"seconds": elapsed, **reading}), file=output, flush=True)
                            check_temperature(reading)
                            try:
                                process.wait(timeout=2)
                            except subprocess.TimeoutExpired:
                                continue
                else:
                    process.wait(timeout=120)
            finally:
                interrupt(process)
                status["exit"] = process.returncode
    finally:
        status["seconds"] = time.monotonic() - started
        document(folder / f"{action}.status.json", status)
    require(status["exit"] == 0, f"{action} exited with {status['exit']}")
    return json.loads(dest.read_bytes())


def verified(result):
    event = result["event_log"]
    evidence = result["evidence"]
    require(all(x is True for x in (
        result["signature_valid"], result["scores_recomputed_match"], result["score_card_matched"],
        event["consistent"], event["telemetry_recomputed"], evidence["consistent"],
    )), "Signature, score, evidence or replay check failed")
    require(evidence["contract_checked_modules"] == 2 and evidence["sampled_metrics"] == 23,
            "Incomplete field evidence")
    for key in ("summary_only_metrics", "unknown_contract_modules", "incomplete_modules",
                "unattempted_modules", "changed_comparability_modules",
                "missing_comparability_records", "cpu_allocation_gaps"):
        require(evidence[key] == 0, f"Unexpected evidence counter {key}")


def preflight_event(events):
    with events.open("rb") as lines:
        for line in lines:
            record = json.loads(line)
            if record["type"] == "run.preflight.completed":
                return record
    raise Stop("Missing run preflight")


def measure(metric, module, context):
    key = metric["key"]
    samples = metric["samples"]
    n = metric["summary"]["n"]
    extended = context["sampling"]["extended"].get(key)
    require(n == (14 if extended is not None else 7) and len(samples) == n + 2,
            "Unexpected adaptive sample count")
    for i, sample in enumerate(samples):
        require(sample["warmup"] is (i < 2) and sample["rep"] == (i if i < 2 else i - 2),
                "Changed repetition order")
        for value in (sample["value"], sample["duration_ms"]):
            require(math.isfinite(value) and value > 0, "Invalid measured sample")
    measured = samples[2:]
    values = [sample["value"] for sample in measured]
    median = statistics.median(values)
    require(math.isclose(metric["value"], median, rel_tol=1e-12), "Wrong metric median")
    suffix = "iterations" if module == "cpu.mixed" else "passes"
    work = context["calibration"][f"{key}.{suffix}"]
    require(type(work) is int and work > 0, "Missing work calibration")
    return {
        "unit": metric["unit"], "direction": metric["direction"], "n": n,
        "median": median, "first_seven": statistics.median(values[:7]),
        "work_per_rep": work, "outliers": len(metric["outliers"]),
        "duration_ms": statistics.median(sample["duration_ms"] for sample in measured),
    }


def analyse(bundle, doctor, expected_hash, target):
    meta, run, scores = bundle["meta"], bundle["run"], bundle["scores"]
    require(meta["agent_build_hash"] == f"sha256:{expected_hash}" and
            meta["agent_version"] == VERSION and meta["build_profile"] == "release" and
            meta["build_target"] == target, "Unexpected agent build")
    require(run["profile"] == "custom" and run["workload_profile"] == "standard"
            and run["state"] == "completed", "Run incomplete or wrong plan")
    require(scores["scoring_model"] == MODEL and scores["uncalibrated"] is True
            and scores["total_is_standard"] is False, "Unexpected score model or status")
    expected = [{"id": k, "version": v} for k, (v, _) in WORKLOADS.items()]
    require(run["modules"] == expected == [m["module"] for m in bundle["modules"]],
            "Wrong workloads or versions")
    metrics, comparability, flags = {}, [], {}
    for module in bundle["modules"]:
        name, context = module["module"]["id"], module["context"]
        require(module["status"] in {"completed", "degraded"}, "Incomplete module")
        flags[name] = {"status": module["status"], "warnings": len(module["warnings"])}
        require(context["threads"] == doctor["effective_cpus"], "Actual worker count changed")
        if name == "memory.bandwidth":
            require(context.get("cache_domains") == doctor["memory_plan"]["cache_domains"],
                    "Actual cache domains changed")
            for key in SHAPE:
                require(context["plan"][key] == doctor["memory_plan"][key], "Actual plan changed")
        sampling = context["sampling"]
        require((context["target_rep_ms"], sampling["base_reps"], sampling["max_reps"],
                 sampling["stability_bound"]) == (300, 7, 14, 0.15), "Unexpected sampling plan")
        comparability.append(context["darcbench.comparability"]["fingerprint"])
        require(len(module["metrics"]) == WORKLOADS[name][1], "Incomplete metrics")
        for metric in module["metrics"]:
            key = name + "." + metric["key"]
            require(key not in metrics, "Duplicate metric")
            metrics[key] = measure(metric, name, context)
    return {"duration_ms": run["duration_ms"], "flags": flags, "metrics": metrics}, comparability


def spread(values):
    middle = statistics.median(values)
    mad = statistics.median(abs(value - middle) for value in values)
    return {
        "min": min(values), "median": middle, "max": max(values),
        "cv": statistics.stdev(values) / statistics.mean(values),
        "scaled_relative_mad": 1.4826 * mad / middle,
    }


def summarise(runs):
    require(len(runs) == ATTEMPTS, "Require the complete series")
    keys = runs[0]["metrics"].keys()
    require(all(run["metrics"].keys() == keys for run in runs), "Metric set changed")
    result = {}
    for key in keys:
        observations = [run["metrics"][key] for run in runs]
        require(len({(item["unit"], item["direction"]) for item in observations}) == 1,
                "Metric definition changed")
        result[key] = {
            "unit": observations[0]["unit"], "direction": observations[0]["direction"],
            "selected": spread([item["median"] for item in observations]),
            "first_seven": spread([item["first_seven"] for item in observations]),
            "extensions": sum(item["n"] == 14 for item in observations),
            "measured": sum(item["n"] for item in observations),
            "median_abs_timing_error_fraction": statistics.median(
                abs(item["duration_ms"] / 300 - 1) for item in observations),
        }
    return result


def collect(args, folder, doctor, sensors, scope):
    directory = folder.parent / "state/runs"
    before = set(directory.glob("run_*"))
    try:
        output = invoke(args.binary, folder, "run", PLAN, sensors)
    finally:
        # Retain and verify terminal evidence even on cancellation or refusal.
        new = set(directory.glob("run_*")) - before
        if len(new) == 1:
            run = new.pop()
            require(re.fullmatch("run_[0-9a-f]{32}", run.name), "Unexpected run path")
            bundle, events = run / "bundle.json", run / "events.ndjson"
            document(folder / "evidence.json", {
                "run": run.name,
                "files": {p.name: digest(p) for p in (bundle, events) if p.is_file()},
            })
            result = invoke(args.binary, folder, "verify", [bundle, "--events", events])
        else:
            # Keep the original exception when no run was created.
            run = None
    require(run is not None, "Expected a single new run")
    verified(result)
    data = json.loads(bundle.read_bytes())
    require(data == output and data["run"]["run_id"] == run.name, "Saved bundle differs")
    check_preflight(preflight_event(events))
    require(check_machine(data["environment"]) == scope, "Scope changed")
    return analyse(data, doctor, args.sha256, args.target)


def study(args, report):
    baseline = fingerprints = initial_sensors = None
    for number in range(1, (ATTEMPTS if args.collect else 1) + 1):
        if number > 1:
            print("Waiting 30 minutes before the next attempt.", flush=True)
            time.sleep(IDLE_SECONDS)
        folder = args.output / f"attempt-{number:02d}"
        folder.mkdir(mode=0o700)
        print(f"Checking readiness for attempt {number}.", flush=True)
        require(digest(args.binary) == args.sha256, "Binary digest mismatch")
        inspection = invoke(args.binary, folder, "inspect")
        doctor = invoke(args.binary, folder, "doctor", PLAN)
        scope = admit(inspection, doctor, baseline)
        if baseline is None:
            baseline = doctor
            report.update(scope=scope, workers=doctor["effective_cpus"])
        require(scope == report["scope"], "Scope changed")
        require(shutil.disk_usage(folder).free >= MIN_FREE, "Less than 3 GiB free")
        sensors = monitors()
        if initial_sensors is None:
            initial_sensors = sensors
        require(sensors == initial_sensors, "CPU sensors changed between attempts")
        warnings = [f["check"] for f in doctor["preflight"]["findings"]
                    if f["severity"] != "info"]
        if warnings:
            print(f"Preflight warnings: {', '.join(warnings)}", flush=True)
        reading = observe(sensors)
        document(folder / "starting-temperatures.json", reading)
        check_temperature(reading, baseline_c=baseline["cpu_temp_c"])
        if not args.collect:
            report["status"] = "preview"
            return
        print(f"Running CPU and memory study, attempt {number}/{ATTEMPTS}.", flush=True)
        data, current = collect(args, folder, doctor, sensors, scope)
        report["runs"].append(data)
        if fingerprints is None:
            fingerprints = current
        require(current == fingerprints, "Comparability changed between runs")
        document(folder / "analysis.json", data)
    report["summary"] = summarise(report["runs"])
    report["status"] = "complete"


def study_output(path):
    """Normalise the documented sibling paths without resolving links."""
    raw = path.absolute()
    require(raw.name not in ("", ".."), "Choose a new output directory")
    # Path.absolute() retains '..'. The agent rejects such state paths.
    # Check every original component before collapsing it, even link/../.
    for parent in reversed(raw.parents):
        require(stat.S_ISDIR(parent.lstat().st_mode), "Use real output directories without links")
    output = Path(os.path.abspath(raw))
    info = output.parent.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid() and info.st_mode & 0o077 == 0,
            "The output parent must be yours and private (mode 0700)")
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).with_name("darcbench"))
    parser.add_argument("--sha256", required=True, help="Expected agent digest from a trusted source")
    parser.add_argument("--commit", required=True, help="Full source SHA from the reviewed CI run")
    parser.add_argument("--label", help="Private campaign alias, e.g. H01 (random by default)")
    parser.add_argument("--output", type=Path, required=True, help="New directory in a private parent")
    parser.add_argument("--collect", action="store_true",
                        help="I confirm an authorised, idle, dedicated physical server for five runs")
    args = parser.parse_args()
    if not re.fullmatch("[a-f0-9]{40}", args.commit) or not re.fullmatch("[a-f0-9]{64}", args.sha256):
        parser.error("Expected lowercase full commit and binary SHA-256")
    if args.label is not None and not re.fullmatch("H[0-9]{2}", args.label):
        parser.error("Use a campaign alias H00 to H99")
    if platform.system() != "Linux" or platform.machine() not in {"x86_64", "aarch64"}:
        parser.error("Requires native Linux on x86-64 or AArch64")
    if os.geteuid() == 0 or "microsoft" in platform.release().lower():
        parser.error("Run without root on a dedicated physical Linux server")
    args.target = f"{platform.machine()}-unknown-linux-musl"
    args.binary = args.binary.absolute()
    if args.binary.is_symlink() or not args.binary.is_file() or not os.access(args.binary, os.X_OK):
        parser.error("Use the regular executable from the authenticated package")
    try:
        args.output = study_output(args.output)
    except Stop as exc:
        parser.error(str(exc))
    except OSError:
        parser.error("Cannot inspect the output parent directories")
    os.umask(0o077)
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, signal.default_int_handler)
    try:
        args.output.mkdir(mode=0o700)
    except OSError:
        parser.error("Cannot create a new study directory")
    report = {
        "schema": "darcbench.field/1", "label": args.label or secrets.token_hex(6),
        "version": VERSION, "commit": args.commit, "target": args.target,
        "agent_sha256": args.sha256, "mode": "collect" if args.collect else "preview",
        "status": "incomplete", "runs": [],
    }
    try:
        study(args, report)
    except (Stop, KeyboardInterrupt, OSError, ValueError, KeyError, TypeError,
            subprocess.SubprocessError) as exc:
        report["stop"] = str(exc) if isinstance(exc, Stop) else type(exc).__name__
        print(f"Study stopped. {report['stop']}", file=sys.stderr)
        return 2
    finally:
        document(args.output / "report.json", report)
    print(f"Study {report['status']}. Keep the entire output private.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
