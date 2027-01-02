#!/usr/bin/env python3
"""Keep field evidence out of new commits. Offline, including on shallow clones."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys


# SHA-256 of the original Git blobs at d74de0405d0799f74c4f73f8413ed2846596b962.
# Closed list. Retire a file by deleting its entry in the same change.
ARCHIVE = "corpus/2026-08"
PINNED = {
    "README.md":
        "0b7d88b270d2b2972b4ca93c38a38782f871679670a14f5a97a3c5e9e3152fd8",
    "run_091150b5bd82f17a78f8b500771d65c8.json":
        "05774aa4157a74f094b77889e272ac7c7c401bd5b39d1242a6885195d3b8a2b7",
    "run_50437d01997f7a2810a44842f0376235.json":
        "999e9645badfa6adcc7d590f19dead7dbbb15742550a560dd5582157e7588d32",
    "run_74bbe75ac71300e484bfb5516d334761.json":
        "58c7dc529bf1a11682d6f0c4b02b11a002049a72451a28528273d2a6f2a9dff0",
    "run_80a1e5d06694a48bf4f64fa406993fd6.json":
        "e00bd29cc8b005f35251a981ae41ec0ddbe9c58921e7b437625a1f10e13144a4",
    "run_90e392e0cc87c9c5c6dac6d50d38010a.json":
        "60d287db6b317ed3704348e8f77ecb93af32e395b15d9693cb798aca1d7a6121",
    "run_f63fb2c08a39402f8b0cafd8c24491b9.json":
        "393b4185bdb1e712e4104e2476acd4f76aae72c7c389006c208a99daf4d21c84",
}


def check_checkout(root, pins):
    corpus = root / "corpus"
    if not pins and not corpus.exists() and not corpus.is_symlink():
        return
    archive = root / ARCHIVE
    if (corpus.is_symlink() or not corpus.is_dir() or set(corpus.iterdir()) != {archive}
            or archive.is_symlink() or not archive.is_dir()
            or {p.name for p in archive.iterdir()} != pins.keys()):
        raise ValueError("unexpected corpus tree")
    for name, digest in pins.items():
        path = archive / name
        if path.is_symlink() or not path.is_file():
            raise ValueError("unexpected file type in corpus")
        with path.open("rb") as source:
            sha = hashlib.sha256()
            for block in iter(lambda: source.read(65536), b""):
                sha.update(block)
        if sha.hexdigest() != digest:
            raise ValueError("altered corpus file")


def check_index(root, pins):
    # A clean worktree can hide a different, staged copy. Inspect the index
    # directly, including modes, and keep arbitrary filenames out of CI logs.
    expected = {f"{ARCHIVE}/{name}".encode(): digest for name, digest in pins.items()}
    # Missing objects in partial clones must fail closed without a network fetch.
    env = dict(os.environ, GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL="")
    options = {"cwd": root, "env": env, "stderr": subprocess.DEVNULL}
    index = subprocess.check_output(["git", "ls-files", "--stage", "-z"], **options)
    for entry in index.split(b"\0")[:-1]:
        metadata, name = entry.split(b"\t", 1)
        mode, oid, stage = metadata.split()
        if name == b"corpus" or name.startswith(b"corpus/"):
            if name not in expected or mode != b"100644" or stage != b"0":
                raise ValueError("unexpected staged corpus entry")
            blob = subprocess.check_output(["git", "cat-file", "blob", oid], **options)
            if hashlib.sha256(blob).hexdigest() != expected.pop(name):
                raise ValueError("altered staged corpus file")
        elif re.fullmatch(
            rb"bundle\.json|events\.ndjson|report\.html|run_.*\.json|darcbench-run-.*\.json",
            name.rsplit(b"/", 1)[-1], re.I,
        ):
            raise ValueError("staged run artifact outside corpus")
    if expected:
        raise ValueError("missing staged corpus file")

    # Also catch renamed JSON exports regardless of extension. Match the
    # agent's serialized keys in any order, including compact JSON.
    args = ["git", "grep", "--cached", "--no-textconv", "-a", "-q", "-E", "--all-match"]
    for field in ("environment", "meta", "modules", "run", "scores", "telemetry", "verdict", "signature"):
        args.extend(["-e", f'"{field}"[[:space:]]*:'])
    result = subprocess.run([*args, "--", ".", ":(exclude)corpus"], **options)
    if result.returncode == 0:
        raise ValueError("possible staged result bundle outside corpus")
    if result.returncode != 1:
        result.check_returncode()
    # A single private diagnostic row can survive a cancelled collection.
    result = subprocess.run([
        "git", "grep", "--cached", "--no-textconv", "-a", "-q", "-E",
        r'"schema"[[:space:]]*:[[:space:]]*"darcbench\.json-timing/[0-9]+"',
        "--", ".",
    ], **options)
    if result.returncode == 0:
        raise ValueError("staged JSON timing trace")
    if result.returncode != 1:
        result.check_returncode()


def check(root, pins):
    check_checkout(root, pins)
    check_index(root, pins)


if __name__ == "__main__":
    try:
        check(Path(__file__).resolve().parents[1], PINNED)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        reason = str(error) if isinstance(error, ValueError) else "cannot inspect checkout or index"
        sys.exit(f"Privacy check failed ({reason}). See docs/PRIVACY.md.")
    print("Corpus privacy check passed.")
