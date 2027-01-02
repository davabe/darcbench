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

VERSION = "0.3.0-rc.3"
MODEL = "dbs/0.3.0-dev"
SCHEMA = "darcbench.field/2"
WORKLOADS = {"cpu.mixed": ("4.0.0", 10), "memory.bandwidth": ("4.0.0", 13)}
MODULE_VERSIONS = {name: version for name, (version, _) in WORKLOADS.items()}
EXPECTED_MODULES = " and ".join(f"{name}@{version}" for name, version in MODULE_VERSIONS.items())
PLAN = ["--profile", "standard", "--modules", ",".join(WORKLOADS)]
SHAPE = ("single_bytes", "multi_bytes_per_thread", "cache_bytes", "peak_alloc_bytes")
ATTEMPTS = 5
IDLE_SECONDS = 1800
MIN_FREE = 3 << 30
# These are additional limits for this supervised field protocol.
MAX_RUN_SECONDS = 900
MAX_C = 85
TARGET_MS = 300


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
        require(code not in {"system.production", "system.listener_coverage", "system.load", "storage.md_raid",
                             "cpu.thermal", "memory.swap"}, "Review host safety")
        if finding["severity"] != "info":
            require(code in {"cpu.governor", "memory.allocation", "environment.load_ceiling"},
                    "Review preflight warnings")


def core_declared(preflight):
    matches = [f for f in preflight["findings"] if f["check"] == "cpu.core_channels"]
    require(len(matches) <= 1, "Duplicate core sensor declaration")
    return bool(matches)


def check_machine(inventory):
    system = inventory["platform"]
    require(not system["running_as_root"], "Use a non-root account")
    require(system["scope"] in {"bare_metal", "unknown"}, "This study excludes guests")
    require(inventory["software"]["production_likelihood"] == "unlikely",
            "Potential production services")
    md = inventory.get("storage", {}).get("md_raid")
    if md is not None:
        require(isinstance(md, dict) and type(md.get("arrays")) is int and md["arrays"] > 0
                and all(type(md.get(k)) is int and md[k] == 0
                        for k in ("checking", "rebuilding", "degraded", "unknown")),
                "Review Linux software RAID activity or coverage")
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
    require(doctor.get("module_versions") == MODULE_VERSIONS,
            f"Wrong workload versions in doctor. Expected {EXPECTED_MODULES}")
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
    require(margin is None or (math.isfinite(margin) and margin > 10),
            "Insufficient starting thermal margin")
    coverage = doctor.get("cpu_core_coverage")
    require(core_declared(doctor["preflight"]) == (coverage is not None),
            "Inconsistent doctor thermal source")
    if coverage is not None:
        require(type(coverage["channels"]) is int
                and coverage["channels"] == inspect["inventory"]["cpu"]["physical_cores"]
                and coverage["channels"] > 0 and coverage["alarm"] is False
                and coverage["at_max"] is False and margin is not None
                and doctor["cpu_critical_margin_partial"] is False, "Unsafe core coverage")
    # A missing domain prevents signing the memory comparability record.
    domains = doctor["memory_plan"].get("cache_domains")
    require(isinstance(domains, dict) and all(domains.get(k) for k in ("l2", "last_level")),
            "Cache domain coverage is incomplete")
    if baseline is not None:
        require(temperature <= baseline["cpu_temp_c"] + 5, "Host has not cooled down")
        require(coverage == baseline.get("cpu_core_coverage"), "Thermal source changed")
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
    maximum_mc: int | None = None
    core_layout: tuple | None = None


def optional_read(path):
    try:
        return path.read_text().strip()
    except FileNotFoundError:
        return None


def md_snapshot(root=Path("/sys/block"), table=Path("/proc/mdstat")):
    """Check visible arrays, retaining their identities only in process memory."""
    try:
        arrays = []
        for device in sorted(root.iterdir()):
            if not device.name.startswith("md"):
                continue
            md = device / "md"
            level = (md / "level").read_text().strip()
            action = optional_read(md / "sync_action")
            degraded = optional_read(md / "degraded")
            plain = level in ("linear", "raid0")
            require(level and (action == "idle" or (plain and action is None))
                    and (degraded == "0" or (plain and degraded is None)),
                    "Linux software RAID is busy, degraded or unreadable")
            arrays.append((device.name, level))
        # Membership only. Never use a name from the proc table as a path.
        proc = optional_read(table)
        if proc is not None:
            names = {parts[0] for line in proc.splitlines() if len(parts := line.split()) >= 2
                     and parts[0].startswith("md") and parts[1] == ":"}
            require(names == {name for name, _ in arrays}, "Linux software RAID coverage changed")
        return tuple(arrays)
    except (OSError, UnicodeError):
        raise Stop("Cannot check Linux software RAID activity") from None


def critical_limit(path):
    raw = optional_read(path.with_name(path.name.removesuffix("input") + "crit"))
    if raw is None:
        return None
    require(raw.isdecimal() and 40_000 <= int(raw) <= 150_000, "Invalid CPU critical limit")
    return int(raw)


def paired_limit(path, label):
    # Tctl is a cooling control value. No limit applies to it as a temperature.
    return None if label == "Tctl" else critical_limit(path)


def cpu_list(path):
    ids = []
    for token in path.read_text().strip().split(","):
        require(re.fullmatch(r"[0-9]+(?:-[0-9]+)?", token), "Invalid CPU list")
        bounds = [int(n) for n in token.split("-")]
        require(bounds[0] <= bounds[-1] < 65536 and (not ids or ids[-1] < bounds[0]),
                "Invalid CPU range")
        ids.extend(range(bounds[0], bounds[-1] + 1))
    return tuple(ids)


def core_topology(root):
    cpus = root.parent / "devices/system/cpu"
    online = cpu_list(cpus / "online")
    require(online == cpu_list(cpus / "present"), "Offline CPUs in core-only mode")
    layout, groups, packages, dies = [], {}, {}, {}
    for cpu in online:
        base = cpus / f"cpu{cpu}/topology"
        package, core = (int((base / key).read_text()) for key in ("physical_package_id", "core_id"))
        die = int((base / "die_id").read_text())
        require(min(package, die, core) >= 0 and dies.setdefault(package, die) == die,
                "Invalid or multi-die CPU topology")
        siblings = cpu_list(base / "thread_siblings_list")
        groups.setdefault((package, core), []).append(cpu)
        layout.append((cpu, package, die, core, siblings))
    for _, package, _, core, siblings in layout:
        require(siblings == tuple(groups[package, core]), "Inconsistent SMT topology")
    for package, core in groups:
        packages.setdefault(package, []).append(core)
    return tuple(layout), sorted(sorted(ids) for ids in packages.values())


def core_monitors(root):
    """Require a complete set of single-die Intel core channels or refuse."""
    folders = sorted(d for d in (root / "hwmon").glob("hwmon*")
                     if optional_read(d / "name") == "coretemp")
    if not folders:
        return []
    layout, expected = core_topology(root)
    devices, observed, sensors = set(), [], []
    for folder in folders:
        device = (folder / "device").resolve(strict=True)
        require(re.fullmatch(r"coretemp\.[0-9]+", device.name) and device not in devices,
                "Ambiguous coretemp device")
        devices.add(device)
        ids = []
        labels = sorted(folder.glob("temp*_label"))
        require({p.stem.removesuffix("_label") for p in labels} ==
                {p.stem.removesuffix("_input") for p in folder.glob("temp*_input")},
                "Unpaired core sensor")
        for label in labels:
            text = label.read_text().strip()
            match = re.fullmatch(r"Core ([0-9]+)", text)
            require(match, "Unexpected coretemp label")
            core = int(match[1])
            # Drivers number channels by core ID or by discovery order.
            require(core not in ids, "Duplicate core label")
            ids.append(core)
            stem = label.name.removesuffix("label")
            path = folder / f"{stem}input"
            critical = critical_limit(path)
            maximum = int((folder / f"{stem}max").read_text())
            require(critical is not None and 0 < maximum <= critical, "Invalid core sensor limits")
            identity = ((folder / "name", "coretemp"), (label, text))
            sensors.append(Sensor(path, identity, critical, maximum, (root, device, layout)))
        observed.append(sorted(ids))
    require(sorted(observed) == expected, "Incomplete physical core coverage")
    return sensors


def monitors(root=Path("/sys/class")):
    """Freeze the identity of each CPU sensor and its initial critical limit."""
    sensors = []
    for folder in sorted((root / "hwmon").glob("hwmon*")):
        name = folder / "name"
        driver = optional_read(name)
        if driver not in {"coretemp", "k10temp", "zenpower"}:
            continue
        labels = {p: p.read_text().strip() for p in sorted(folder.glob("temp*_label"))}
        if driver == "coretemp":
            chosen = [p for p, text in labels.items() if p.name == "temp1_label"
                      and re.fullmatch(r"Package id [0-9]+", text)]
        else:
            chosen = [p for p, text in labels.items() if text == "Tdie"]
        if driver == "k10temp" and not chosen:
            # Recent kernels omit Tdie when Tctl has no offset.
            chosen = [p for p, text in labels.items() if p.name == "temp1_label" and text == "Tctl"]
        for label in chosen:
            path = label.with_name(label.name.removesuffix("label") + "input")
            sensors.append(Sensor(path, ((name, driver), (label, labels[label])),
                                  paired_limit(path, labels[label])))
    for zone in sorted((root / "thermal").glob("thermal_zone*")):
        kind = zone / "type"
        value = kind.read_text().strip()
        if re.search("cpu|pkg|x86|soc", value, re.I):
            sensors.append(Sensor(zone / "temp", ((kind, value),), None))
    if not sensors:
        sensors = core_monitors(root)
    require(sensors, "Independent CPU temperature observation unavailable")
    return sensors


def observe(sensors):
    peak, margins = 0, []
    core_mode = sensors and sensors[0].core_layout is not None
    if core_mode:
        require(monitors(sensors[0].core_layout[0]) == sensors, "Core sensor coverage changed")
    alarm = at_max = False
    for path, identity, critical, maximum, _ in sensors:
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
            require(paired_limit(path, identity[-1][1]) == critical, "CPU critical limit changed")
            if maximum is not None:
                status = path.with_name(prefix + "crit_alarm").read_text().strip()
                require(status in {"0", "1"}, "Invalid core critical alarm")
                alarm |= status == "1"
                at_max |= value >= maximum
            if critical is not None:
                margins.append(critical - value)
        peak = max(peak, value)
    require(peak, "Independent CPU temperature observation unavailable")
    result = {"max_c": peak / 1000, "min_critical_margin_c": min(margins) / 1000 if margins else None,
              "sensors": len(sensors), "critical_limits": len(margins)}
    if core_mode:
        result["cpu_core_coverage"] = {"channels": len(sensors), "alarm": alarm, "at_max": at_max}
    return result


def check_temperature(reading, *, baseline_c=None):
    coverage = reading.get("cpu_core_coverage")
    if coverage is not None:
        require(not coverage["alarm"] and not coverage["at_max"], "Core thermal alarm or maximum")
        require(reading["critical_limits"] == coverage["channels"] == reading["sensors"]
                and reading["min_critical_margin_c"] is not None, "Incomplete core margins")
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


def refusal_summary(path, root=Path("/sys/class/hwmon")):
    """Annotate an existing doctor refusal. Never echo arbitrary agent output."""
    try:
        data = json.loads(path.read_bytes())
        preflight = data["preflight"]
        notes = []
        if preflight.get("risk") == "production_risk":
            notes.append("production risk")
        # Only fixed labels may reach public CI logs. Messages can contain
        # private paths, listener details or other machine-specific data.
        for finding in preflight.get("findings", []):
            code = finding.get("check")
            if code in ("system.production", "system.listener_coverage", "system.load", "storage.md_raid"):
                notes.append(code)
            elif finding.get("blocking") is True:
                if code in ("state.directory", "storage.free_space", "storage.results_space",
                            "storage.results_inodes", "storage.scratch_space", "cpu.thermal", "memory.allocation",
                            "memory.worker_budget", "run.retained_evidence", "modules.dependencies"):
                    notes.append(code)
                else:
                    notes.append("other blocker")
        indicators = data.get("production_indicators")
        if "system.production" in notes and isinstance(indicators, dict):
            if indicators.get("hosting_panel") is True:
                notes.append("hosting panel")
            if indicators.get("service_listener") is True:
                notes.append("service listener")
        if "cpu_temp_c" in data and data["cpu_temp_c"] is None:
            notes.append("CPU temperature unavailable")
            if core_only_visible(root):
                notes.append("Intel core channels visible without a package channel")
        return " (" + ", ".join(dict.fromkeys(notes)) + ")" if notes else ""
    except (OSError, ValueError, TypeError, KeyError, AttributeError, RecursionError):
        return ""


def core_only_visible(root):
    """Diagnostic labels only. Never substitute core readings for package data."""
    found = False
    try:
        for device in root.glob("hwmon*"):
            if optional_read(device / "name") != "coretemp":
                continue
            for label in device.glob("temp*_label"):
                value = label.read_text().strip()
                if re.fullmatch(r"Package id [0-9]+", value):
                    return False
                if re.fullmatch(r"Core [0-9]+", value):
                    found = True
    except (OSError, ValueError):
        return False
    return found


def invoke(binary, folder, action, arguments=(), sensors=None):
    command = [binary, "--home", folder.parent / "state", "--json", action, *arguments]
    started = time.monotonic()
    status = {"started_unix": time.time(), "exit": None}
    dest = folder / f"{action}.json"
    try:
        arrays = md_snapshot() if action == "run" else None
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
                            require(md_snapshot() == arrays, "Linux software RAID membership changed")
                            # Account for acquisition and evidence writes before waiting.
                            remaining = MAX_RUN_SECONDS - (time.monotonic() - started)
                            require(remaining > 0, "Study wall time limit reached")
                            try:
                                process.wait(timeout=min(2, remaining))
                            except subprocess.TimeoutExpired:
                                continue
                        # A successful exit between checks cannot waive the deadline.
                        require(time.monotonic() - started < MAX_RUN_SECONDS,
                                "Study wall time limit reached")
                        require(md_snapshot() == arrays, "Linux software RAID membership changed")
                else:
                    process.wait(timeout=120)
            finally:
                interrupt(process)
                status["exit"] = process.returncode
    finally:
        status["seconds"] = time.monotonic() - started
        document(folder / f"{action}.status.json", status)
    if status["exit"] != 0:
        detail = refusal_summary(dest) if action == "doctor" else ""
        raise Stop(f"{action} exited with {status['exit']}{detail}")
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


def interior_gap(values):
    """Largest relative spacing with at least two measurements on each side."""
    ordered = sorted(values)
    return max((ordered[i] - ordered[i - 1]) / ordered[i]
               for i in range(2, len(ordered) - 1))


def replacement_range(values):
    """Exact median bounds if one measurement changes, at fixed sample count."""
    ordered = sorted(values)
    # The median is monotone in every observation. To minimise it, replace
    # a maximum by a minimum. The opposite replacement maximises it.
    return [statistics.median([ordered[0], *ordered[:-1]]),
            statistics.median([*ordered[1:], ordered[-1]])]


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
    within = spread(values)
    median = within["median"]
    require(math.isclose(metric["value"], median, rel_tol=1e-12), "Wrong metric median")
    suffix = "iterations" if module == "cpu.mixed" else "passes"
    work = context["calibration"][f"{key}.{suffix}"]
    require(type(work) is int and work > 0, "Missing work calibration")
    return {
        "unit": metric["unit"], "direction": metric["direction"], "n": n,
        "median": median, "first_seven": statistics.median(values[:7]),
        "work_per_rep": work, "outliers": len(metric["outliers"]),
        "warmup_ms": [sample["duration_ms"] for sample in samples[:2]],
        "within_cv": within["cv"], "within_scaled_relative_mad": within["scaled_relative_mad"],
        "interior_gap_fraction": interior_gap(values),
        "median_after_one_replacement": replacement_range(values),
        "duration_ms": statistics.median(sample["duration_ms"] for sample in measured),
    }


def check_build(meta, expected_hash, target):
    require(meta.get("agent_build_hash") == f"sha256:{expected_hash}" and
            meta.get("agent_version") == VERSION and meta.get("build_profile") == "release" and
            meta.get("build_target") == target, "Unexpected agent build")


def pinned_plan(args):
    # Check inside each executing process, including after a path replacement
    # between the preview and collection. Keep the independent file digest.
    return [*PLAN, "--expect-agent-sha256", args.sha256]


def analyse(bundle, doctor, expected_hash, target):
    run, scores = bundle["run"], bundle["scores"]
    check_build(bundle["meta"], expected_hash, target)
    require(run["profile"] == "custom" and run["workload_profile"] == "standard"
            and run["state"] == "completed", "Run incomplete or wrong plan")
    require(scores["scoring_model"] == MODEL and scores["uncalibrated"] is True
            and scores["total_is_standard"] is False, "Unexpected score model or status")
    expected = [{"id": k, "version": v} for k, v in MODULE_VERSIONS.items()]
    require(run["modules"] == expected == [m["module"] for m in bundle["modules"]],
            f"Wrong workloads or versions in bundle. Expected {EXPECTED_MODULES}")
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
                 sampling["stability_bound"]) == (TARGET_MS, 7, 14, 0.15), "Unexpected sampling plan")
        comparability.append(context["darcbench.comparability"]["fingerprint"])
        require(len(module["metrics"]) == WORKLOADS[name][1], "Incomplete metrics")
        for metric in module["metrics"]:
            key = name + "." + metric["key"]
            require(key not in metrics, "Duplicate metric")
            metrics[key] = measure(metric, name, context)
    return {"duration_ms": run["duration_ms"], "flags": flags, "metrics": metrics,
            "module_versions": {m["id"]: m["version"] for m in run["modules"]}}, comparability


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
        errors = [abs(item["duration_ms"] / TARGET_MS - 1) for item in observations]
        work = [item["work_per_rep"] for item in observations]
        result[key] = {
            "unit": observations[0]["unit"], "direction": observations[0]["direction"],
            "selected": spread([item["median"] for item in observations]),
            "first_seven": spread([item["first_seven"] for item in observations]),
            "extensions": sum(item["n"] == 14 for item in observations),
            "measured": sum(item["n"] for item in observations),
            "median_abs_timing_error_fraction": statistics.median(errors),
            "max_abs_timing_error_fraction": max(errors),
            "median_within_cv": statistics.median(item["within_cv"] for item in observations),
            "max_within_cv": max(item["within_cv"] for item in observations),
            "work_per_rep_min": min(work), "work_per_rep_max": max(work),
        }
    return result


def check_signed_thermals(doctor, signed, bundle):
    """A completed field series must retain the same independently observed source."""
    expected = doctor.get("cpu_core_coverage")
    summary = bundle.get("telemetry", {})
    require(core_declared(signed) == (expected is not None)
            and summary.get("cpu_core_coverage") == expected, "Signed thermal source changed")
    # The agent can catch peaks between two independent readings, including
    # on package sensors. A thermal zone need not expose a critical limit.
    peak, margin = summary.get("cpu_temp_c_max"), summary.get("cpu_critical_margin_c_min")
    samples = summary.get("samples", 0)
    require(samples > 0 and peak is not None and 0 < peak < MAX_C,
            "Missing or unsafe signed CPU temperature")
    if expected is not None or doctor.get("cpu_critical_margin_c") is not None:
        require(margin is not None and summary.get("cpu_critical_margin_samples") == samples,
                "Incomplete signed CPU margins")
    require(margin is None or (math.isfinite(margin) and margin > 5),
            "Unsafe signed CPU margin")
    if expected is not None:
        require(summary.get("cpu_critical_margin_partial", False) is False,
                "Incomplete signed core readings")


def collect(args, folder, doctor, sensors, scope):
    directory = folder.parent / "state/runs"
    before = set(directory.glob("run_*"))
    try:
        output = invoke(args.binary, folder, "run", pinned_plan(args), sensors)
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
    signed = preflight_event(events)
    check_preflight(signed)
    check_signed_thermals(doctor, signed, data)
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
        doctor = invoke(args.binary, folder, "doctor", pinned_plan(args))
        check_build(doctor, args.sha256, args.target)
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
        require(reading.get("cpu_core_coverage") == doctor.get("cpu_core_coverage"),
                "Agent and observer disagree on core coverage")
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
        "schema": SCHEMA, "label": args.label or secrets.token_hex(6),
        "module_versions": MODULE_VERSIONS,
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
