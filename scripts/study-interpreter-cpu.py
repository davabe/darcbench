#!/usr/bin/env python3
"""Audit isolated interpreter CPU controls. No benchmark or network activity."""

import argparse
import hashlib
import itertools
import json
import math
from pathlib import Path
import statistics
import subprocess


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def fields(raw):
    rows = [line.split() for line in raw.splitlines()]
    values = {key: int(value) for key, value in rows}
    require(len(rows) == len(values), "duplicate cgroup field")
    return values


def fraction(resources, name, cpus):
    before, after = (fields(resources[key][name])["usage_usec"] for key in ("pre", "post"))
    require(after >= before, "regressing usage_usec")
    return 100 * (after - before) / (resources["wall"] * 1_000_000 * cpus)


def distribution(samples):
    if not samples:
        return None
    return {
        "n": len(samples),
        "mean": statistics.mean(samples),
        "median": statistics.median(samples),
        "p95": sorted(samples)[math.ceil(0.95 * len(samples)) - 1],
        "maximum": max(samples),
        "minimum": min(samples),
    }


def excursions(samples, threshold):
    qualifying = [x >= threshold for x in samples]
    longest = max((sum(group) for match, group in itertools.groupby(qualifying) if match), default=0)
    return {"count": sum(qualifying), "longest": longest}


def reconstruct(ticks, resources, cpus):
    """Recover both formulas from public clocks or the diagnostic build's paired reads."""
    hz = resources.get("study_hz")
    trace = resources.get("study")
    if trace is None and not any("cpu_time" in tick for tick in ticks):
        return None
    if trace is not None:
        require(hz > 0 and len(trace) == len(ticks) + 1, "unaligned diagnostic trace")
        rows = []
        for line in trace:
            fields = line.split()
            require(len(fields) == 11 and fields[0] == "STUDY", "diagnostic row")
            rows.append([int(n) for n in fields[1:9]] + [float(n) for n in fields[9:]])
    nominal, old, split, errors, offsets = [], [], [], [], []
    for i, tick in enumerate(ticks):
        if trace is not None:
            a, b = rows[i:i + 2]
            require(a[2] == b[2] == cpus and a[0] <= a[1] < b[0] <= b[1], "diagnostic endpoints")
            require((b[6], b[7]) == tuple(tick["cgroup_cpu"][k] for k in ("usage_usec", "elapsed_usec")),
                    "diagnostic group")
            require(b[8:] == [tick["cpu_busy_pct"], tick["cpu_external_busy_pct"]], "diagnostic rates")
            elapsed = 500 * (b[0] + b[1] - a[0] - a[1])
            total, busy, process = (b[j] - a[j] for j in (3, 4, 5))
        else:
            t = tick["cpu_time"]
            require(t["online_cpus"] == cpus, "online count changed")
            elapsed, hz = t["elapsed_ns"], t["ticks_per_second"]
            total, busy, process = (t[k + "_ticks"] for k in ("total", "busy", "process"))
        require(total > 0 and 0 <= busy <= total and process >= 0 and elapsed > 0 and hz > 0,
                "invalid interval")
        expected = elapsed * cpus * hz * 1e-9
        nominal.append(total / expected)
        old.append(100 * max(0, busy - process) / total)
        split.append(100 * max(0, busy / total - process / expected))
        measured = old[-1] if trace is not None else split[-1]
        errors.append(abs(measured - tick["cpu_external_busy_pct"]))
        require(abs(100 * busy / total - tick["cpu_busy_pct"]) <= 1e-11, "busy formula")
        if tick.get("cpu_interval_ticks") == 1 and (group := tick.get("cgroup_cpu")):
            offsets.append(100 * (process / expected - group["usage_usec"] / group["elapsed_usec"] / cpus))
    require(max(errors, default=0) <= 1e-11, "residual formula")
    return {
        "source": "sidecar" if trace is not None else "event_log",
        "total_ticks_over_capacity": distribution(nominal),
        "common_clock_pct": distribution(old), "separate_clocks_pct": distribution(split),
        "process_minus_cgroup_pp": distribution(offsets), "replay_error_pp": distribution(errors),
    }


def audit(binary, folder):
    bundle, events, sidecar = [folder / s for s in ("bundle.json", "events.ndjson", "resources.json")]
    b = json.loads(bundle.read_bytes())
    r = json.loads(sidecar.read_bytes())
    checked = json.loads(subprocess.check_output(
        [binary, "verify", str(bundle), "--events", str(events), "--json"], timeout=60
    ))
    require(checked["signature_valid"] and checked["scores_recomputed_match"]
            and checked["evidence"]["consistent"] and checked["event_log"]["consistent"]
            and checked["event_log"]["telemetry_recomputed"], f"verification failed in {folder}")
    run = b["run"]
    require(run["workload_profile"] == "quick" and run["profile"] == "custom"
            and run["state"] == "completed" and r["code"] == 0, "unexpected run")
    (module,) = b["modules"]
    require(module["module"]["id"] == folder.name + ".runtime"
            and module["status"] in ("completed", "degraded")
            and len(module["metrics"]) == 7, "unexpected module")
    doctor = r["doctor"]
    cpu = b["environment"]["cpu"]
    cpus = cpu["proc_stat_cpu_count"]
    require(cpus == cpu["affinity_cpu_count"] == cpu["logical_cpus"]
            == doctor["effective_cpus"] == 2, "CPU scope")
    require(doctor["preflight"]["passed"] and doctor["preflight"]["estimated_network_bytes"] == 0,
            "preflight")
    require(0 < run["duration_ms"] / 1000 <= r["wall"], "clock coverage")
    peer = "peer.cpu.stat" in r["pre"]
    quota = 28000 if folder.parent.name.startswith("x86-probe14-") else 14000
    if folder.parent.name.startswith(("x86-probe14-", "x86-peer-")):
        require(peer, "missing control")
    if folder.parent.name.startswith("x86-residual-"):
        require(not peer, "unexpected control")
    for point in (r["pre"], r["post"]):
        require(point["cpu.max"].strip() == "max 100000" and int(point["memory.max"]) == 1 << 30,
                "runtime budget")
        require(("peer.cpu.stat" in point) == peer, "peer lifecycle")
        if peer:
            require(point["peer.cpu.max"].strip() == f"{quota} 100000", "control budget")
        for prefix in (["", "peer."] if peer else [""]):
            memory = fields(point[prefix + "memory.events"])
            require(all(memory[key] == 0 for key in ("high", "max", "oom", "oom_kill")), "memory event")
    records = [json.loads(line) for line in events.read_bytes().splitlines()]
    require(all(event["run_id"] == run["run_id"] and event["seq"] == i
                for i, event in enumerate(records)), "event order")
    ticks = [e for e in records if e["type"] == "module.telemetry"]
    valid = [e for e in ticks if not (e.get("cpu_unavailable") or e.get("cpu_external_unavailable"))]
    residual = [e["cpu_external_busy_pct"] for e in valid]
    telemetry = b["telemetry"]
    require(len(ticks) == telemetry["samples"] and len(valid) == telemetry["cpu_external_samples"],
            "telemetry coverage")
    if valid:
        require(math.isclose(max(residual), telemetry["cpu_external_busy_pct_max"]), "peak mismatch")
    # Process attribution and cgroup membership have different scopes. Only
    # compare adjacent intervals. A long interval cannot be compared to the
    # latest shorter cgroup delta after a missing machine counter.
    adjacent = [e for e in valid if e.get("cpu_interval_ticks") == 1 and e.get("cgroup_cpu")]
    machine_minus_group = [
        e["cpu_busy_pct"] - 100 * e["cgroup_cpu"]["usage_usec"] / (e["cgroup_cpu"]["elapsed_usec"] * cpus)
        for e in adjacent
    ]
    peer_pct = fraction(r, "peer.cpu.stat", cpus) if peer else None
    return {
        "trial": folder.parent.name, "runtime": folder.name, "workload": module["module"]["version"],
        "sha256": {p.name: digest(p) for p in (bundle, events, sidecar)},
        "run_id": run["run_id"], "status": module["status"],
        "warnings": [w["code"] for w in module["warnings"]],
        "wall_s": r["wall"], "duration_ms": run["duration_ms"],
        "runtime_cgroup_pct": fraction(r, "cpu.stat", cpus), "peer_cgroup_pct": peer_pct,
        "memory_peak_bytes": int(r["post"]["memory.peak"]), "max_rss_kib": r["maxrss_kib"],
        "temperature_max_c": telemetry.get("cpu_temp_c_max"),
        "steal_max_pct": telemetry.get("cpu_steal_pct_max"),
        "ticks": len(ticks), "unavailable": len(ticks) - len(valid),
        "peer_quota_usec_per_100ms": quota if peer else None,
        "cpu_clocks": reconstruct(valid, r, cpus),
        "median_minus_peer_pp": statistics.median(residual) - peer_pct if peer and valid else None,
        "zero": residual.count(0), "residual_pct": distribution(residual),
        "machine_minus_runtime_pct": distribution(machine_minus_group),
        "mean_minus_peer_pp": statistics.mean(residual) - peer_pct if peer and valid else None,
        "at_least_10": excursions(residual, 10), "at_least_40": excursions(residual, 40),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify-with", type=Path, required=True, help="trusted local DARCBench binary")
    parser.add_argument("trials", type=Path, nargs="+", help="one directory per VM with php and node subdirectories")
    args = parser.parse_args()
    binary = args.verify_with.resolve(strict=True)
    rows = [audit(binary, trial / runtime) for trial in args.trials for runtime in ("php", "node")]
    require(len({row["run_id"] for row in rows}) == len(rows), "repeated run")
    print(json.dumps({"verifier_sha256": digest(binary), "runs": rows}, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
