#!/usr/bin/env python3
"""Exercise the actual release package and rejection cases in a temporary directory."""

import argparse
import hashlib
import os
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/package-static.sh"
TARGETS = ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl")


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def check_inventory(directory, version, target):
    model = json.loads((directory / "COMPONENTS.cdx.json").read_bytes())
    app = model["metadata"]["component"]
    require((model["bomFormat"], model["specVersion"]) == ("CycloneDX", "1.6"), "SBOM format")
    require((app["name"], app["version"]) == ("darcbench", version), "SBOM version")
    properties = {entry["name"]: entry["value"] for entry in app["properties"]}
    require(properties["darcbench:target"] == target, "SBOM target")
    ids = {(item["name"], item["version"]) for item in model["components"]}
    require(len(ids) == len(model["components"]), "Duplicate component")
    names = {name for name, _ in ids}
    require({"react", "react-dom", "scheduler", "vite", "ring", "SQLite", "musl",
             "Rust standard library", "libunwind", "Zig compiler runtime"} <= names,
            "Missing web, Cargo or runtime component")
    require(not any(n.startswith("darcbench-") for n in names), "Local crate in third-party list")
    notices = (directory / "THIRD-PARTY-NOTICES.txt").read_text(encoding="utf-8")
    for item in model["components"]:
        purl = item.get("purl", "")
        name, ver = item["name"], item["version"]
        if purl.startswith("pkg:cargo/"):
            require(f"{name}-{ver}/" in notices, f"No notices for {name}")
        if purl.startswith("pkg:npm/"):
            require(f"npm {name}@{ver}\n" in notices, f"No npm notice for {name}")
    for marker in ("CloudFlare Ltd.", "ARM Inc.", "The BoringSSL Authors",
                   "Sun Microsystems", "Dmitry Vyukov", "Actyx AG", "serde_json-"):
        require(marker in notices, f"Missing source attribution for {marker}")


def exercise(target, version, dist, base):
    name = f"darcbench-v{version}-{target}"
    original = dist / f"{name}.tar.gz"
    incoming = base / "incoming"
    incoming.mkdir()
    archive = incoming / original.name
    digest = incoming / f"{name}.binary.sha256"
    shutil.copyfile(original, archive)
    shutil.copyfile(dist / digest.name, digest)

    def verify(case, valid=False):
        dest = base / case
        result = subprocess.run([SCRIPT, "verify", target, version, dest, incoming],
                                capture_output=True, check=False)
        require((result.returncode == 0) == valid,
                f"{case} unexpectedly returned {result.returncode} {result.stderr[:240]!r}")
        return dest

    clean = verify("original", True)
    check_inventory(clean / name, version, target)
    for source in ("scripts/field-study.py", "scripts/verify-field-study.py",
                   "scripts/study-field-timing.py", "scripts/check-reference.py",
                   "scripts/recording.py", "scripts/study-cycle-windows.py", "docs/FIELD-STUDY.md"):
        require((clean / name / Path(source).name).read_bytes() == (ROOT / source).read_bytes(),
                f"Missing or changed field kit member {source}")
        if source.endswith(".py") and source != "scripts/recording.py":
            subprocess.run(["python3", "-I", clean / name / Path(source).name, "--help"],
                           cwd=base, stdout=subprocess.DEVNULL, check=True)
    require((clean / name / "CYCLE-WINDOWS.md").read_bytes()
            == (ROOT / "docs/experiments/2027-01-02-cycle-windows.md").read_bytes(),
            "Missing or changed cycle window guide")
    original_sum = hashlib.sha256(original.read_bytes()).hexdigest()
    require((clean / f"{target}.sha256").read_text() == f"{original_sum}  {original.name}\n",
            "The tested archive digest must refer to the original bytes")
    digest.write_bytes(b"")
    verify("missing-binary-digest")
    shutil.copyfile(dist / digest.name, digest)

    # Use the real packer's format and timestamp. Make sure reconstruction
    # alone matches before changing any member.
    stage = base / "stage"
    directory = stage / name
    shutil.copytree(clean / name, directory)
    mtime = subprocess.check_output(["git", "-C", ROOT, "log", "-1", "--format=%ct"],
                                    text=True).strip()

    def repack(*extra):
        with archive.open("wb") as output:
            subprocess.run(["tar", "--format=ustar", "--sort=name", f"--mtime=@{mtime}",
                            "--owner=0", "--group=0", "--numeric-owner", "-C", stage,
                            "--use-compress-program=gzip -n -9", "-cf", "-", name, *extra],
                           stdout=output, check=True)

    repack()
    require(archive.read_bytes() == original.read_bytes(), "Repack control failed")
    repack(f"{name}/darcbench")
    verify("duplicate-binary")
    (directory / "README.md").write_bytes(b"changed\n")
    repack()
    verify("modified-document")
    shutil.copyfile(clean / name / "README.md", directory / "README.md")
    (directory / "field-study.py").write_bytes(b"print('changed')\n")
    repack()
    verify("modified-field-kit")
    shutil.copyfile(clean / name / "field-study.py", directory / "field-study.py")
    (directory / "verify-field-study.py").unlink()
    repack()
    verify("missing-field-verifier")
    shutil.copyfile(clean / name / "verify-field-study.py", directory / "verify-field-study.py")
    (directory / "check-reference.py").unlink()
    repack()
    verify("missing-reference-check")
    shutil.copyfile(clean / name / "check-reference.py", directory / "check-reference.py")
    for relative in ("recording.py", "study-cycle-windows.py", "CYCLE-WINDOWS.md"):
        (directory / relative).unlink()
        repack()
        verify("missing-" + relative)
        shutil.copyfile(clean / name / relative, directory / relative)
    member = directory / "COMPONENTS.cdx.json"
    member.write_text(member.read_text().replace(target, next(t for t in TARGETS if t != target)))
    repack()
    verify("other-target")
    member.unlink()
    repack()
    verify("missing-inventory")
    member.symlink_to("LICENSE")
    repack()
    verify("linked-inventory")
    member.unlink()
    shutil.copyfile(clean / name / member.name, member)
    (directory / "THIRD-PARTY-NOTICES.txt").write_bytes(b"incomplete\n")
    repack()
    verify("modified-notices")
    print(f"Verified {target} package, reproducibility, inventory and ten rejection cases")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("version")
    parser.add_argument("dist", type=Path)
    args = parser.parse_args()
    os.umask(0o022)
    with tempfile.TemporaryDirectory() as temp:
        exercise(args.target, args.version, args.dist, Path(temp))
