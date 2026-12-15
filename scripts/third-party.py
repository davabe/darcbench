#!/usr/bin/env python3
"""Collect the static agent's distribution inventory without fetching anything."""

import argparse
from collections import defaultdict
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tomllib
from urllib.parse import quote

ROOT = Path(__file__).resolve().parents[1]
TARGETS = ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl")
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
NOTICE = re.compile(
    r"^(?:licen[cs]|notice|copy(?:ing|right)|patents|authors|unlicense|"
    r"third.party|credits|acknowledg)", re.IGNORECASE
)
# Additional notices embedded in source rather than separate files.
# Review the ranges and per-target digests together when upgrading.
EXCERPTS = {
    "curve25519-dalek-5.1.0/src/scalar.rs": (3, 7),
    "curve25519-dalek-5.1.0/src/backend/vector/scalar_mul/pippenger.rs": (3, 5),
    "futures-channel-0.3.33/src/mpsc/queue.rs": (1, 26),
    "ident_case-1.0.1/src/lib.rs": (17, 23),
    "ring-0.17.14/README.md": (1, 7),
    "serde_json-1.0.157/src/lexical/mod.rs": (1, 9),
    "sync_wrapper-1.0.2/src/lib.rs": (1, 15),
    "thread_local-1.1.10/src/thread_id.rs": (1, 6),
    "tracing-subscriber-0.3.23/src/fmt/time/datetime.rs": (1, 193),
}
SQLITE = "libsqlite3-sys-0.39.1/sqlite3/sqlite3.c"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def run(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def verified(path, digest):
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == digest, f"Checksum mismatch for {path}")
    return io.BytesIO(data)


def component(name, version, expression, *, purl=None, source=None):
    entry = {"type": "library", "name": name, "version": version}
    if expression:
        entry["licenses"] = [{"expression": expression}]
    if purl:
        entry["purl"] = purl
    if source:
        url, algorithm, digest = source
        entry["externalReferences"] = [{
            "type": "distribution", "url": url,
            "hashes": [{"alg": algorithm, "content": digest}],
        }]
    return entry


def cargo_graph(target):
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
    packages = {(p["name"], p["version"]): p for p in lock["package"]}
    tree = run("cargo", "tree", "--color", "never", "--offline", "--locked", "--target", target,
               "-p", "darcbench-agent", "-e", "normal", "--prefix", "none",
               "--format", "{p}|{l}")
    graph = {}
    for row in tree.splitlines():
        package, license_id = row.removesuffix(" (*)").rsplit("|", 1)
        name, version, *_ = package.split()
        key = (name, version.removeprefix("v"))
        locked = packages[key]
        if "source" not in locked:
            require(name.startswith("darcbench-"), f"Review local dependency {package}")
            continue
        require(locked["source"] == CRATES_IO and license_id, f"Review {package}")
        graph[key] = (locked["checksum"], license_id.replace("/", " OR "))
    require(graph, "The agent dependency graph is empty")
    return graph


def ring_header(text):
    # ring attributes individual files. Keep the original leading licence
    # comments, including the alternate MIT and BoringSSL permissions.
    match = re.search(r"^(?://|/\*|#|@) (?:Copyright|Permission)", text[:1024], re.M)
    if not match:
        require("copyright" not in text[:1500].lower(), "Review new ring attribution format")
        return ""
    start = text[match.start():]
    if start.startswith("/*"):
        return start[:start.index("*/") + 2]
    return start.split("\n\n", 1)[0]


def cargo_inputs(target, notices):
    registry = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "registry/cache"
    remaining = set(EXCERPTS) | {SQLITE}
    for (name, version), (digest, expression) in sorted(cargo_graph(target).items()):
        stem = f"{name}-{version}"
        files = list(registry.glob(f"index.crates.io-*/{stem}.crate"))
        require(len(files) == 1, f"Need one cached crates.io archive for {stem}")
        url = f"https://static.crates.io/crates/{name}/{stem}.crate"
        yield component(name, version, expression, purl=f"pkg:cargo/{name}@{quote(version)}",
                        source=(url, "SHA-256", digest))
        found = False
        with tarfile.open(fileobj=verified(files[0], digest), mode="r:gz") as archive:
            for member in archive:
                if not member.isfile():
                    continue
                path = member.name
                require(path.startswith(stem + "/"), f"Bad path in {stem}")
                if NOTICE.match(Path(path).name):
                    text = archive.extractfile(member).read().decode()
                    found = True
                elif path in EXCERPTS:
                    first, last = EXCERPTS[path]
                    lines = archive.extractfile(member).read().decode().splitlines()
                    text = "\n".join(lines[first - 1:last])
                    remaining.remove(path)
                    path += f" lines {first}-{last}"
                elif path == SQLITE:
                    lines = archive.extractfile(member).read().decode().splitlines()
                    version_id = re.fullmatch(r'#define SQLITE_VERSION\s+"([\d.]+)"', lines[469])
                    require(version_id, "Review SQLite source and version")
                    yield component("SQLite", version_id[1], None, source=(url, "SHA-256", digest))
                    text = "\n".join(lines[32:41] + [lines[469], lines[471]])
                    remaining.remove(path)
                    path += " lines 33-41, 470, 472"
                elif name == "ring" and Path(path).suffix in (".c", ".h", ".pl", ".rs", ".S"):
                    text = ring_header(archive.extractfile(member).read().decode())
                    if not text:
                        continue
                    path += " header"
                elif path.endswith(".rs") and ("/src/" in path or path == f"{stem}/lib.rs"):
                    source = archive.extractfile(member).read(4096)
                    header = re.match(rb"(?://(?![!/])[^\n]*\n)+", source)
                    if not header or b"Copyright " not in header[0]:
                        continue
                    require(len(header[0]) < 4000, f"Review long header in {path}")
                    text = header[0].decode()
                    path += " header"
                else:
                    continue
                require(text.strip() and "\0" not in text, f"Invalid notice in {path}")
                notices[text].append(path)
        require(found, f"Review missing notice files for {stem}")
    require(not remaining, f"Review source notices for {sorted(remaining)}")


def web_inputs(notices):
    packages = json.loads((ROOT / "distribution/web-components.json").read_text())
    for entry in packages:
        name, version = entry["name"], entry["version"]
        url = f"https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"
        notices[entry["notice"]].append(f"npm {name}@{version}")
        yield component(name, version, entry["license"], purl=f"pkg:npm/{name}@{version}",
                        source=(url, "SHA-512", entry["sha512"]))


def native_inputs(notices):
    # Reuse exactly the pin verified by the static builder.
    script = (ROOT / "scripts/build-static.sh").read_text()
    version = re.search(r'^ZIG_VERSION="([\d.]+)"$', script, re.M)[1]
    digest = re.search(r'^ZIG_SHA256="([a-f0-9]{64})"$', script, re.M)[1]
    tools = Path(os.environ.get("DARCBENCH_TOOLCHAIN_DIR", ROOT / ".toolchain"))
    stem = f"zig-x86_64-linux-{version}"
    source = (f"https://ziglang.org/download/{version}/{stem}.tar.xz", "SHA-256", digest)
    data = verified(tools / f"{stem}.tar.xz", digest)
    required = {"LICENSE", "lib/libc/musl/COPYRIGHT", "lib/libunwind/LICENSE.TXT",
                "lib/libunwind/src/dwarf2.h", "lib/libc/musl/src/internal/version.h"}
    musl = None
    with tarfile.open(fileobj=data, mode="r|xz") as archive:
        for member in archive:
            if not member.isfile():
                continue
            file = member.name.removeprefix(stem + "/")
            if file in required:
                text = archive.extractfile(member).read().decode()
                required.remove(file)
                if file.endswith("version.h"):
                    musl = re.fullmatch(r'#define VERSION "([\d.]+)"\s*', text)
                    continue
                if file.endswith("dwarf2.h"):
                    text = "\n".join(text.splitlines()[9:14])
                notices[text].append(member.name)
            elif re.fullmatch(r"lib/libc/musl/src/(math|complex|regex|crypt)/[^/]+\.[ch]", file):
                # musl's COPYRIGHT refers to additional terms in individual sources.
                text = archive.extractfile(member).read().decode()
                for block in re.findall(r"/\*.*?\*/", text, re.S):
                    if re.search(r"Copyright.*[12]\d{3}", block, re.I):
                        notices[block].append(member.name)
    require(musl and not required, "Review runtime sources in the Zig distribution")
    yield component("musl", musl[1], "MIT", source=source)
    yield component("Zig compiler runtime", version, "MIT", source=source)
    yield component("libunwind", f"zig-{version}", "Apache-2.0 WITH LLVM-exception",
                    source=source)


def rust_inputs(notices, out):
    pin = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
    require(run("rustc", "--version").split()[1] == pin, "Use the pinned Rust compiler")
    docs = Path(run("rustc", "--print", "sysroot")) / "share/doc/rust"
    (out / "RUST-COPYRIGHT.html").write_bytes((docs / "COPYRIGHT-library.html").read_bytes())
    for license_id in ("Apache-2.0", "MIT", "LLVM-exception", "Unicode-3.0"):
        path = f"licenses/{license_id}.txt"
        notices[(docs / path).read_text()].append(f"Rust {pin} {path}")
    return component("Rust standard library", pin, "MIT OR Apache-2.0")


def generate(target, out):
    out.mkdir()
    notices = defaultdict(list)
    components = [
        *cargo_inputs(target, notices), *web_inputs(notices),
        *native_inputs(notices), rust_inputs(notices, out),
    ]
    project = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]
    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application", "name": "darcbench", "version": project["version"],
                "licenses": [{"expression": project["license"]}],
                "properties": [
                    {"name": "darcbench:target", "value": target},
                    {"name": "darcbench:coverage",
                     "value": "Normal Cargo graph including proc macros, dashboard modules "
                              "and selected bundled runtimes. See THIRD-PARTY-NOTICES.txt."},
                ],
            },
        },
        "components": components,
    }
    (out / "COMPONENTS.cdx.json").write_text(json.dumps(bom, indent=2) + "\n")
    with (out / "THIRD-PARTY-NOTICES.txt").open("w", encoding="utf-8") as output:
        output.write(
            "DARCBench static Linux agent for " + target + "\n\n"
            "COMPONENTS.cdx.json lists third-party normal Cargo dependencies including\n"
            "procedural macros, web modules and selected native runtime sources.\n"
            "Distribution hashes identify the upstream archives used as inputs.\n"
            "Some sources contribute only part of a component. Coverage excludes\n"
            "build-only tooling, development dependencies, external services and\n"
            "operator-provided software. See RUST-COPYRIGHT.html for Rust library\n"
            "credits. Texts shared by multiple inputs appear once below.\n"
        )
        for text, paths in sorted(notices.items(), key=lambda item: min(item[1])):
            output.write("\n" + "=" * 72 + "\n")
            output.write("\n".join(sorted(paths)) + "\n\n" + text + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("output", type=Path, help="New directory for the three package members")
    args = parser.parse_args()
    generate(args.target, args.output)
