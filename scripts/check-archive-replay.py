#!/usr/bin/env python3
"""Compare verification by both packaged agents without exporting recordings."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import runpy
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def verify(binary, work, data, changed):
    # A fixed relative name keeps paths identical in both native jobs.
    (work / "bundle.json").write_bytes(data)
    result = subprocess.run(
        [binary, "--home", "state", "--json", "verify", "bundle.json"],
        cwd=work, env={"HOME": str(work), "LC_ALL": "C"}, stdin=subprocess.DEVNULL,
        capture_output=True, timeout=30,
    )
    if result.returncode != (3 if changed else 0):
        raise ValueError("unexpected verification exit code")
    report = json.loads(result.stdout)
    valid = not changed
    field = "total" if changed else None
    if (report["signature_valid"] is not valid
            or report["scores_recomputed_match"] is not valid
            or report["score_card_matched"] is not valid
            or report["score_mismatch_field"] != field
            or report["score_card_mismatch_field"] != field
            or report["evidence"]["consistent"] is not True
            or report["event_log"] is not None
            or report["verdict"]["state"] != ("invalid" if changed else "partial")):
        raise ValueError("unexpected historical verification result")
    return result.stdout


def record(binary, output):
    guard = runpy.run_path(str(ROOT / "scripts/check-corpus.py"))
    pins = guard["PINNED"]
    guard["check_checkout"](ROOT, pins)
    files = sorted(name for name in pins if name.endswith(".json"))
    if not files:
        raise ValueError("no pinned recordings for compatibility checks")
    digest = hashlib.sha256()
    with tempfile.TemporaryDirectory() as tmp:
        for name in files:
            original = (ROOT / guard["ARCHIVE"] / name).read_bytes()
            document = json.loads(original)
            scores = document["scores"]
            # Reformat before editing, so JSON round-trip errors cannot make
            # the negative control pass for the wrong reason.
            control = json.dumps(document, allow_nan=False).encode()
            scores["total"] = 0.0 if scores["total"] != 0 else 1.0
            edited = json.dumps(document, allow_nan=False).encode()
            good = verify(binary, Path(tmp), original, False)
            if verify(binary, Path(tmp), control, False) != good:
                raise ValueError("verification changed with JSON formatting")
            bad = verify(binary, Path(tmp), edited, True)
            digest.update(bytes.fromhex(pins[name]))
            for reply in (good, bad):
                digest.update(hashlib.sha256(reply).digest())
    with output.open("xb") as out:
        out.write(digest.hexdigest().encode("ascii") + b"\n")
    print(f"Verified {len(files)} archived bundles, reformatted copies and edited totals")


def compare(directory):
    values = []
    for arch in ("aarch64", "x86_64"):
        path = directory / f"tested-{arch}-unknown-linux-musl/archive-replay.sha256"
        if path.is_symlink() or not path.is_file() or path.stat().st_size != 65:
            raise ValueError("missing or incomplete native verification record")
        data = path.read_bytes()
        if not re.fullmatch(rb"[a-f0-9]{64}\n", data):
            raise ValueError("malformed native verification record")
        values.append(data)
    if values[0] != values[1]:
        raise ValueError("packaged agents disagree on archived evidence")
    print("Native archive verification agrees across both architectures")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    run = commands.add_parser("record")
    run.add_argument("agent", type=Path)
    run.add_argument("output", type=Path)
    commands.add_parser("compare").add_argument("inputs", type=Path)
    args = parser.parse_args()
    if args.command == "record":
        record(args.agent.resolve(strict=True), args.output)
    else:
        compare(args.inputs)
