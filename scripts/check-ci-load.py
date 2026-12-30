#!/usr/bin/env python3
"""Allow a bounded quiet interval after compilation on Linux CI workers."""

import argparse
import json
import math
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time


# Use the agent's system.load warning threshold as a starting condition.
# Affinity bounds the visible processors here. The agent still performs
# its own complete inventory, quota checks and live monitoring.
MAX_LOAD_PER_CPU = 0.70
TIMEOUT = 180
INTERVAL = 5


def read_load():
    return os.getloadavg()[0], len(os.sched_getaffinity(0))


def service_present(status, data):
    """Only a service listener alone can warrant waiting before a live test."""
    if not isinstance(data, dict) or status not in (0, 2):
        raise ValueError("Doctor failed")
    flags = data.get("production_indicators")
    plan = data.get("preflight")
    if (data.get("modules") != ["cpu.mixed"]
            or not isinstance(flags, dict) or not isinstance(plan, dict)
            or flags.get("hosting_panel") is not False
            or not isinstance(flags.get("service_listener"), bool)
            or plan.get("passed") is not (status == 0)
            or not isinstance(plan.get("findings"), list)):
        raise ValueError("Missing readiness information or hosting panel detected")
    production = False
    for finding in plan["findings"]:
        if (not isinstance(finding, dict) or finding.get("blocking") is not False
                or finding.get("severity") not in ("info", "warning")
                or not isinstance(finding.get("check"), str)
                or finding["check"] in ("storage.md_raid", "system.listener_coverage",
                                        "system.load", "cpu.thermal", "memory.swap")):
            raise ValueError("Blocking finding, incomplete coverage or unsuitable host")
        production |= finding["check"] == "system.production"
    if production != flags["service_listener"]:
        raise ValueError("Inconsistent production indicators")
    if production and plan.get("risk") == "production_risk" and status == 2:
        return True
    if production or status or plan.get("risk") != "heavy_load":
        raise ValueError("Unexpected preflight decision")
    return False


def check_agent(agent):
    # Suppress environment-specific output. Only a fresh, no-load preview
    # may be repeated. Every workload still performs its own preflight.
    with tempfile.TemporaryDirectory() as folder:
        result = subprocess.run([agent, "--home", Path(folder) / "state", "--json",
                                 "doctor", "--modules", "cpu.mixed"],
                                cwd=folder, stdin=subprocess.DEVNULL, capture_output=True,
                                timeout=15, check=False)
        try:
            data = json.loads(result.stdout)
        except (UnicodeError, ValueError, RecursionError):
            raise ValueError("Invalid readiness preview") from None
        return service_present(result.returncode, data)


def wait_for_idle(read=read_load, clock=time.monotonic, sleep=time.sleep, service=None):
    started = clock()
    deadline = started + TIMEOUT
    listener = False
    while True:
        load, cpus = read()
        if not math.isfinite(load) or load < 0 or cpus < 1:
            raise ValueError("Missing CPU capacity or invalid one-minute load")
        now = clock()
        per_cpu = load / cpus
        if per_cpu <= MAX_LOAD_PER_CPU and now <= deadline and service is not None:
            listener = service()
            now = clock()
        if per_cpu <= MAX_LOAD_PER_CPU and not listener and now <= deadline:
            return now - started, per_cpu
        if now >= deadline:
            reason = "service listener on last preview" if listener else "load or preview deadline"
            raise TimeoutError(f"CI readiness timed out after {TIMEOUT}s "
                               f"({reason}, last load per CPU {per_cpu:.3f})")
        sleep(min(INTERVAL, deadline - now))


def test_loopback(binary):
    """Require a separate network and prove that a real listener stops the preview."""
    if [name for _, name in socket.if_nameindex()] != ["lo"]:
        raise ValueError("A loopback-only CI namespace is required")
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        # A conventional cache port is a strong signal even on loopback.
        listener.bind(("127.0.0.1", 11211))
        listener.listen(1)
        if not check_agent(binary):
            raise ValueError("Doctor accepted a service listener")
    print("Loopback only, service listener refused", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", type=Path, help="check for service listeners before live workloads")
    parser.add_argument("--test-loopback", action="store_true", help="also require a private CI network")
    args = parser.parse_args()
    if args.test_loopback and not args.agent:
        parser.error("--test-loopback requires --agent")
    try:
        if args.agent:
            binary = args.agent.resolve(strict=True)
            elapsed, ratio = wait_for_idle(service=lambda: check_agent(binary))
            if args.test_loopback:
                test_loopback(binary)
                if check_agent(binary):
                    raise ValueError("Listener remained after isolation test")
        else:
            elapsed, ratio = wait_for_idle()
    except subprocess.TimeoutExpired:
        raise SystemExit("CI readiness preview timed out") from None
    except (OSError, ValueError) as error:
        raise SystemExit(f"CI readiness failed. {error}") from error
    extra = ", no service listener" if args.agent else ""
    print(f"CI load per CPU {ratio:.3f} after {elapsed:.1f}s{extra}")
