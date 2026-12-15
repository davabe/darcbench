#!/usr/bin/env bash
# Print one dated CHANGELOG section. The optional workspace check is for
# releases only, so older versions remain readable after a version bump.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exec python3 -I - "$ROOT" "$@" <<'PY'
import argparse
import datetime
import json
from pathlib import Path
import re

parser = argparse.ArgumentParser(prog="scripts/release-notes.sh")
parser.add_argument("root", type=Path, help=argparse.SUPPRESS)
parser.add_argument("version", help="0.3.0 or 0.3.0-rc.1, without a leading v")
parser.add_argument("--check-workspace", action="store_true")
args = parser.parse_args()
version = args.version

# Release tags use SemVer without build metadata. Numeric identifiers must
# be canonical, including the individual identifiers in a prerelease.
number = r"(?:0|[1-9][0-9]*)"
ident = rf"(?:{number}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
if not re.fullmatch(rf"{number}\.{number}\.{number}(?:-{ident}(?:\.{ident})*)?", version):
    parser.error("expected X.Y.Z or X.Y.Z-prerelease")

if args.check_workspace:
    import tomllib

    workspace = tomllib.loads((args.root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]
    lock = tomllib.loads((args.root / "Cargo.lock").read_text(encoding="utf-8"))
    web = json.loads((args.root / "apps/web/package.json").read_text(encoding="utf-8"))
    versions = {"workspace": workspace["package"]["version"], "dashboard": web["version"]}
    for name, dep in workspace["dependencies"].items():
        if isinstance(dep, dict) and "path" in dep:
            versions[f"dependency {name}"] = dep.get("version")
    for package in lock["package"]:
        if "source" not in package:
            versions[f"locked {package['name']}"] = package["version"]
    for source, value in versions.items():
        if value != version:
            parser.error(f"{source} has version {value}, expected {version}")

lines = (args.root / "CHANGELOG.md").read_text(encoding="utf-8").splitlines()
heading = f"## [{version}]"
matches = [i for i, line in enumerate(lines) if line.startswith(heading)]
if len(matches) != 1:
    parser.error(f"CHANGELOG.md needs exactly one '{heading} — YYYY-MM-DD' section")
start = matches[0]
date = lines[start].removeprefix(heading + " — ")
try:
    if datetime.date.fromisoformat(date).isoformat() != date:
        raise ValueError
except ValueError:
    parser.error(f"{heading} must have a valid date in the format ' — YYYY-MM-DD'")

stop = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("## ")), len(lines))
body = "\n".join(lines[start + 1:stop]).strip()
if not body:
    parser.error(f"CHANGELOG.md has no release notes under {heading}")

if args.check_workspace:
    # Only the selected dated section describes this checkout. Historical
    # sections and the unreleased work can refer to different contracts.
    expected = {}
    for path in sorted((args.root / "benchmarks").rglob("*.json")):
        doc = json.loads(path.read_text(encoding="utf-8"))
        module = doc["id"]
        if module in expected:
            parser.error(f"duplicate workload manifest for {module}")
        expected[module] = doc["version"]
    if not expected:
        parser.error("no workload manifests found")
    observed = {}
    for module, tag in re.findall(r"`([a-z][a-z0-9_.]*)@([^`\s]+)`", body):
        if module in observed:
            parser.error(f"{heading} repeats {module}")
        observed[module] = tag
    problems = []
    for module in sorted(expected.keys() | observed.keys()):
        if module not in expected:
            problems.append(f"unknown workload {module}")
        elif module not in observed:
            problems.append(f"missing `{module}@{expected[module]}`")
        elif observed[module] != expected[module]:
            problems.append(f"{module} has version {observed[module]}, expected {expected[module]}")
    if problems:
        parser.error(f"{heading} workload versions disagree with the catalogue\n" + "\n".join(problems))

# Reserve space for the workflow's verification instructions. If even the
# summary is too long, link the full section instead of truncating its text.
link = f"https://github.com/davabe/darcbench/blob/v{version}/CHANGELOG.md"
limit = 120_000
if len(body) > limit:
    summary = re.split(r"(?m)^### ", body, maxsplit=1)[0].strip()
    if 0 < len(summary) <= limit:
        print(summary, end="\n\n")
    print(f"See [CHANGELOG.md]({link}) for the full list of changes.")
else:
    print(f"{body}\n\n---\nSource of these notes: [CHANGELOG.md]({link}).")
PY
