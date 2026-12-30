#!/usr/bin/env python3
"""Exercise the documented field preview on an isolated native CI runner."""

import hashlib
import json
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile


def require(ok, reason):
    if not ok:
        raise SystemExit(reason)


def check(agent, commit):
    kit = runpy.run_path(str(Path(__file__).with_name("field-study.py")))
    with tempfile.TemporaryDirectory(prefix="darcbench-field-") as tmp:
        root = Path(tmp).resolve()
        package = root / "package"
        package.mkdir(mode=0o700)
        digest = hashlib.sha256(agent.read_bytes()).hexdigest()
        shutil.copy(agent, package / "darcbench")
        for name in ("field-study.py", "study-field-timing.py", "verify-field-study.py", "check-reference.py"):
            shutil.copy(agent.with_name(name), package)
        result = subprocess.run(
            [sys.executable, "-I", "field-study.py", "--commit", commit, "--sha256", digest,
             "--label", "H01", "--output", "../preview"],
            cwd=package, timeout=300, capture_output=True,
        )
        preview = root / "preview"
        attempt = preview / "attempt-01"
        report = json.loads((preview / "report.json").read_bytes())
        require(report["mode"] == "preview" and not report["runs"]
                and not (attempt / "run.json").exists() and not (preview / "state").exists(),
                "The field preview must not start a measurement or create agent state")
        require(report["commit"] == commit and report["agent_sha256"] == digest
                and report["schema"] == kit["SCHEMA"] and report["version"] == kit["VERSION"]
                and report["module_versions"] == kit["MODULE_VERSIONS"],
                "The field preview lost its package identity")
        for command in ("inspect", "doctor"):
            status = json.loads((attempt / f"{command}.status.json").read_bytes())
            if status["exit"] != 0:
                detail = ""
                if command == "doctor":
                    detail = kit["refusal_summary"](attempt / "doctor.json")
                raise SystemExit(f"Packaged field preview failed at {command}{detail}")
        doctor = json.loads((attempt / "doctor.json").read_bytes())
        require(doctor["agent_build_hash"] == "sha256:" + digest
                and doctor["build_target"] == report["target"]
                and doctor["build_profile"] == "release",
                "Field doctor did not identify the packaged release build")
        plan = doctor["preflight"]
        require(doctor["profile"] == "custom" and doctor["workload_profile"] == "standard"
                and doctor["modules"] == ["cpu.mixed", "memory.bandwidth"]
                and doctor["module_versions"] == report["module_versions"]
                and plan["passed"] is True and all(plan[key] == 0 for key in (
                    "estimated_network_bytes", "estimated_bytes_written", "estimated_write_volume_bytes")),
                "Unexpected field plan or failed admission")
        inspection = json.loads((attempt / "inspect.json").read_bytes())
        require(inspection["redacted"] is True, "Expected redacted inspection")
        screen = subprocess.run(
            [sys.executable, "-I", "check-reference.py", "--json"],
            input=(attempt / "inspect.json").read_bytes(), cwd=package, timeout=30, capture_output=True,
        )
        require(screen.returncode in (0, 1) and not screen.stderr, "Packaged reference check failed")
        findings = json.loads(screen.stdout)
        require(findings["manual_review_required"] is True and findings["inspection_signed"] is False
                and findings["scratch_binding_checked"] is False
                and screen.returncode == int(bool(findings["conflicts"])),
                "The reference screen must distinguish inventory checks from qualification")
        scope = inspection["inventory"]["platform"]["scope"]
        if scope in ("virtual_machine", "container"):
            require("bare_metal" in findings["conflicts"], "A guest cannot be a reference system")
            require(result.returncode == 2 and report["status"] == "incomplete"
                    and report.get("stop") == "This study excludes guests",
                    "The field preview must explicitly exclude guests")
        else:
            # Some hosted runners cannot identify their hypervisor or read a CPU sensor.
            domains = doctor["memory_plan"]["cache_domains"]
            ready = result.returncode == 0 and report["status"] == "preview" and domains is not None
            missing = (result.returncode == 2 and report["status"] == "incomplete"
                       and doctor["cpu_temp_c"] is None
                       and report.get("stop") == "Missing or high starting CPU temperature")
            no_cache = (result.returncode == 2 and report["status"] == "incomplete"
                        and domains is None
                        and report.get("stop") == "Cache domain coverage is incomplete")
            require(ready or missing or no_cache, "Unexpected field preview outcome")
        refused = subprocess.run(
            [sys.executable, "-I", "verify-field-study.py", "--commit", commit, "--sha256", digest,
             "--label", "H01", "--json", "../preview"],
            cwd=package, timeout=30, capture_output=True,
        )
        require(refused.returncode == 2 and not refused.stdout
                and b"Need a complete current study" in refused.stderr
                and not (preview / "state").exists(),
                "The packaged verifier must reject a preview without emitting results")
        print("Packaged field preview checked without collecting measurements")


if __name__ == "__main__":
    check(Path(sys.argv[1]).absolute(), sys.argv[2])
