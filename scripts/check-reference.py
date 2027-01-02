#!/usr/bin/env python3
"""Check a redacted inspection against the recorded parts of DARC-REF-1.

No agent or workload runs here. A screen cannot qualify reference hardware.
"""

import argparse
import json
import math
from pathlib import Path
import re
import sys

# Use fixed labels in both human and machine-readable reports. Never print
# inventory values, hostnames, device names, paths or free-form guard text.
LABELS = {
    "bare_metal": "Bare-metal classification",
    "regular_user": "Unprivileged execution",
    "service_check": "Production likelihood classified as unlikely",
    "linux": "Linux",
    "architecture": "x86-64",
    "distribution": "Debian",
    "release": "Debian 12",
    "kernel": "Linux 6.1",
    "physical_cores": "8 physical cores",
    "logical_cpus": "16 effective CPUs",
    "affinity_cpu_count": "16 CPUs in the allowed set",
    "proc_stat_cpu_count": "16 CPUs in system counters",
    "smt": "Hardware siblings visible",
    "governor": "Performance governor on the observed CPU",
    "cpu_quota": "No visible quota below 16 CPUs",
    "md_status": "Linux MD arrays idle without reported degradation",
    "cpu_workers": "16 workers in the CPU workload",
    "memory_workers": "16 workers in the memory workload",
    "filesystem": "ext4 scratch filesystem",
    "access_time": "relatime on the scratch mount",
    "mirror": "Two-member Linux MD RAID1 with metadata 1.2",
    "nvme": "Two distinct NVMe slots backing the workload",
}
MANUAL = (
    "Physical identity, vendor, firmware, x86-64-v3 and sustained CPU frequency",
    "64 GB dual-channel DDR5-4800 ECC, population and controller settings",
    "Both datacenter SSDs, PCIe 4.0 links, RAID health and actual scratch location",
    "Symmetric unmetered 1 Gbit/s service, routes and traffic permission",
    "Mitigations, all CPU policies, limits, cooling, idle time and background activity",
)


def screen(inventory, modules=None):
    platform, cpu, storage = (inventory[k] for k in ("platform", "cpu", "storage"))
    if not all(isinstance(d, dict) for d in (cpu, platform, storage)):
        raise ValueError("Expected platform, CPU and storage records")
    checks = {}

    def compare(key, observed, expected):
        if observed is None or observed == "unknown":
            checks[key] = None
        elif type(observed) is not type(expected):
            raise ValueError("Unexpected inventory type")
        else:
            checks[key] = observed == expected

    compare("bare_metal", platform["scope"], "bare_metal")
    compare("regular_user", platform["running_as_root"], False)
    compare("service_check", inventory["software"]["production_likelihood"], "unlikely")
    compare("linux", platform["os"], "linux")
    compare("architecture", platform["architecture"], "x86_64")
    compare("distribution", platform.get("distribution"), "debian")
    compare("release", platform.get("distribution_version"), "12")
    kernel = platform.get("kernel_release")
    if kernel not in (None, "unknown") and not isinstance(kernel, str):
        raise ValueError("Invalid kernel release")
    checks["kernel"] = bool(re.match(r"^6\.1(?:[.-]|$)", kernel)) if kernel and kernel != "unknown" else None
    compare("physical_cores", cpu.get("physical_cores"), 8)
    for field in ("logical_cpus", "affinity_cpu_count", "proc_stat_cpu_count"):
        compare(field, cpu.get(field), 16)
    compare("smt", cpu.get("smt_enabled"), True)
    compare("governor", cpu.get("governor"), "performance")
    quota = platform.get("cgroup_cpu_limit")
    if quota is not None:
        if type(quota) not in (int, float) or not math.isfinite(quota) or quota <= 0:
            raise ValueError("Invalid quota")
        checks["cpu_quota"] = quota >= 16
    else:
        checks["cpu_quota"] = True if platform.get("cgroup_cpu_budgets") == [] else None

    md = storage.get("md_raid")
    checks["md_status"] = None
    if md is not None:
        if not all(type(md[k]) is int and md[k] >= 0 for k in (
            "arrays", "checking", "rebuilding", "degraded", "unknown"
        )):
            raise ValueError("Invalid Linux MD inventory")
        mismatches = md.get("mismatch_reports", 0)
        if not (type(mismatches) is int and 0 <= mismatches <= md["arrays"]
                and all(md[k] <= md["arrays"] for k in ("checking", "rebuilding", "degraded", "unknown"))
                and md["checking"] + md["rebuilding"] <= md["arrays"]):
            raise ValueError("Inconsistent Linux MD counts")
        if md["checking"] or md["rebuilding"] or md["degraded"]:
            checks["md_status"] = False
        elif md["arrays"] and not md["unknown"]:
            checks["md_status"] = True

    # The inventory alone cannot associate a mount with the benchmark file.
    # After the agent checks the storage contract, require the reference
    # layout, a strict subset of the valid layouts supported by the module.
    if modules is not None:
        contexts = {m["module"]["id"]: m["context"] for m in modules}
        compare("cpu_workers", contexts["cpu.mixed"]["threads"], 16)
        compare("memory_workers", contexts["memory.bandwidth"]["threads"], 16)
        mount = contexts["storage.mixed"]["scratch_mount"]
        compare("filesystem", mount["filesystem"], "ext4")
        checks["access_time"] = "relatime" in mount["mount_options"]
        device = mount.get("device") or {}
        members = device.get("raid1") or []
        names = {m["extent"]["name"] for m in members}
        checks["mirror"] = (device.get("metadata_version") == "1.2" and
                            len(names) == len(members) == 2)
        slots = [d for d in storage["devices"] if d["name"] in names]
        checks["nvme"] = (len(slots) == 2 and {d["name"] for d in slots} == names
                          and all(d["transport"] == "nvme" and d.get("rotational") is not True
                                  for d in slots))

    return {
        "matches": [k for k, v in checks.items() if v is True],
        "conflicts": [k for k, v in checks.items() if v is False],
        "unconfirmed": [k for k, v in checks.items() if v is None],
        "md_mismatch_reported": bool(md and md.get("mismatch_reports")),
    }


def unique(items):
    result = dict(items)
    if len(result) != len(items):
        raise ValueError("Duplicate field")
    return result


def number(text):
    v = float(text)
    if not math.isfinite(v):
        raise ValueError("Invalid number")
    return v


def check(raw):
    if len(raw) > 4 << 20:
        raise ValueError("Oversized inspection")
    item = json.loads(raw.decode("utf-8"), object_pairs_hook=unique,
                      parse_float=number, parse_constant=number)
    if item["redacted"] is not True:
        raise ValueError("Use a redacted inspection")
    return {
        "schema": "darcbench.reference-screen/1", "reference": "DARC-REF-1",
        "manual_review_required": True, "inspection_signed": False,
        "scratch_binding_checked": False, **screen(item["inventory"]),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inspection", nargs="?", type=Path, help="File from --json inspect (default stdin)")
    parser.add_argument("--json", action="store_true", help="Print check names without inventory values")
    args = parser.parse_args()
    try:
        limit = (4 << 20) + 1
        if args.inspection is None:
            raw = sys.stdin.buffer.read(limit)
        else:
            with args.inspection.open("rb") as source:
                raw = source.read(limit)
        result = check(raw)
    except (OSError, AttributeError, TypeError, ValueError, KeyError, RecursionError, ArithmeticError):
        parser.error("Expected one redacted JSON inspection, at most 4 MiB")
    if args.json:
        print(json.dumps(result, indent=2))
    else:
        print(f"DARC-REF-1 | unsigned inventory | {len(result['matches'])} checks matched")
        for label, key in (("Mismatch", "conflicts"), ("Unconfirmed", "unconfirmed")):
            for name in result[key]:
                print(f"{label:<12} {LABELS[name]}")
        if result["md_mismatch_reported"]:
            print("Review Linux MD mismatch counters separately.")
        print("Independent review required before a reference run")
        for item in MANUAL:
            print(f"  {item}")
        print("The actual scratch binding is checked later in the signed Deep evidence.")
    return int(bool(result["conflicts"]))


if __name__ == "__main__":
    sys.exit(main())
