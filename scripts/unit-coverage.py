#!/usr/bin/env python3
"""Measure the Rust workspace unit suite using the pinned compiler's LLVM tools.

See docs/TEST-STRATEGY.md. No ignored tests or full_run workloads. All
instrumented objects and profile files live in a fresh temporary directory.
"""
import argparse
from collections import defaultdict
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def output(command, env):
    return subprocess.check_output(command, cwd=ROOT, env=env, text=True)


def tools(env):
    rust = output(["rustc", "-vV"], env)
    llvm = re.search(r"^LLVM version: ([\d.]+)$", rust, re.MULTILINE)
    if not llvm:
        raise ValueError("Cannot determine rustc's LLVM version")
    lib = Path(output(["rustc", "--print", "target-libdir"], env).strip())
    directory = Path(env.get("DARCBENCH_LLVM_TOOLS", lib.parent / "bin")).resolve()
    binaries = [directory / name for name in ("llvm-profdata", "llvm-cov")]
    for binary in binaries:
        if not binary.is_file():
            raise ValueError(f"{binary.name} missing. Install llvm-tools-preview for the pinned toolchain")
        version = output([binary, "--version"], env)
        if not re.search(r"\bLLVM version " + re.escape(llvm[1]) + r"(?:-|\s|$)", version):
            raise ValueError(f"{binary.name} must match rustc's LLVM {llvm[1]}")
    return rust.splitlines()[0], *binaries


def harnesses(stream, target):
    paths = set()
    for line in stream:
        data = json.loads(line)
        if data.get("reason") != "compiler-artifact" or not data["profile"]["test"]:
            continue
        if data["executable"]:
            path = Path(data["executable"]).resolve(strict=True)
            path.relative_to(target)
            paths.add(path)
    if not paths:
        raise ValueError("Cargo returned no test executables")
    return sorted(paths)


def measure(work, env, profdata, cov):
    wrapper = work / "instrument.sh"
    wrapper.write_text('#!/bin/sh\nexec "$@" -C instrument-coverage\n')
    wrapper.chmod(0o700)
    target = work / "target"
    raw = work / "profiles"
    raw.mkdir()
    env.update(
        CARGO_TARGET_DIR=str(target), CARGO_INCREMENTAL="0", CARGO_PROFILE_TEST_DEBUG="1",
        RUSTC_WORKSPACE_WRAPPER=str(wrapper),
        LLVM_PROFILE_FILE=str(work / "build-%p-%m.profraw"),
    )
    cargo = ["cargo", "test", "--locked", "--offline", "--workspace", "--lib", "--bins"]
    build = output([*cargo, "--no-run", "--message-format=json-render-diagnostics"], env)
    tests = harnesses(build.splitlines(), target)
    env["LLVM_PROFILE_FILE"] = str(raw / "%p-%m.profraw")
    subprocess.run([*cargo, "--", "--skip", "full_run", "--quiet"], check=True, cwd=ROOT, env=env)
    merged = work / "unit.profdata"
    subprocess.run([profdata, "merge", "-sparse", "-o", merged, raw], check=True, cwd=ROOT, env=env)
    objects = [arg for exe in tests for arg in ("-object", exe)]
    options = [*objects, "-instr-profile", merged]
    summary = json.loads(output([cov, "export", "-summary-only", *options], env))
    return summary, options, len(tests)


def summarize(document, root):
    """Count only mapped lines in workspace sources, including inline tests."""
    if document["type"] != "llvm.coverage.json.export" or len(document["data"]) != 1:
        raise ValueError("Expected one LLVM coverage export")
    files = {}
    for row in document["data"][0]["files"]:
        path = (root / row["filename"]).resolve()
        if not path.is_relative_to(root):
            continue
        local = path.relative_to(root)
        if len(local.parts) < 4 or local.suffix != ".rs" or local.parts[2] != "src":
            continue
        if local.parts[0] != "crates" and local.parts[:2] != ("apps", "control-plane"):
            continue
        lines = row["summary"]["lines"]
        hit, total = lines["covered"], lines["count"]
        if (type(hit) is not int or type(total) is not int or not 0 <= hit <= total
                or local.as_posix() in files):
            raise ValueError(f"Inconsistent coverage for {local}")
        files[local.as_posix()] = {"covered": hit, "lines": total}
    if not files or not sum(row["lines"] for row in files.values()):
        raise ValueError("No mapped Rust workspace lines")
    groups = defaultdict(lambda: {"covered": 0, "lines": 0})
    for name, row in files.items():
        for key in (name.split("/")[1], "workspace"):
            for field in row:
                groups[key][field] += row[field]
    return {"files": files, "totals": dict(sorted(groups.items()))}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="new private directory for summary.json")
    parser.add_argument("--html", action="store_true", help="include source listings for local review")
    args = parser.parse_args()
    result = args.directory.absolute()
    env = os.environ.copy()
    compiler, profdata, cov = tools(env)
    if result.exists() or result.is_symlink():
        parser.error("Use a new directory for each measurement")
    with tempfile.TemporaryDirectory(prefix="darc-unit-") as tmp:
        data, options, count = measure(Path(tmp).resolve(), env, profdata, cov)
        report = summarize(data, ROOT)
        report.update(compiler=compiler, test_binaries=count, skipped="full_run",
                      scope="Workspace libraries and binaries including test code. Ignored tests excluded.")
        result.mkdir(mode=0o700, parents=True)
        if args.html:
            sources = [ROOT / name for name in report["files"]]
            subprocess.run([cov, "show", *options, "-format=html", "-output-dir", result / "html",
                            "-sources", *sources], cwd=ROOT, env=env, check=True)
        with (result / "summary.json").open("x") as dest:
            json.dump(report, dest, indent=2, sort_keys=True)
            dest.write("\n")
    print("Mapped Rust lines including tests. Ignored tests and full_run excluded.")
    for name, row in report["totals"].items():
        hit, total = row["covered"], row["lines"]
        pct = f"{100*hit/total:.2f}%" if total else "n/a"
        print(f"{name:28} {hit:7} / {total:7}  {pct:>7}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"Unit coverage failed. {exc}", file=sys.stderr)
        sys.exit(1)
