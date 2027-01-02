#!/usr/bin/env -S python3 -I
"""Invoke pinned Zig for cc-rs and rustc. Check the final static agent layout."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

UNITS = ("darcbench", "darcbench_core", "darcbench_inventory", "darcbench_modules",
         "darcbench_protocol", "darcbench_report", "darcbench_scoring")
ALIGNMENT = 4096
SECTION = ".text.darcbench_boundary"


def prepare(args, marker):
    # Zig chooses the target here and ignores rustc's linker optimisation.
    # Keep compiler -O levels and the original order of all other inputs.
    args = [arg for arg in args if not arg.startswith("--target=") and arg != "-Wl,-O1"]
    if not marker or "-o" not in args:
        return args, {}
    if args.count("-o") != 1 or args[-1] == "-o":
        raise ValueError("ambiguous linker output argument")
    output = Path(args[args.index("-o") + 1]).name
    if not re.fullmatch(r"darcbench-[a-f0-9]{16}", output):
        return args, {}
    # ThinLTO with codegen-units=1 supplies exactly one object per project
    # crate. Put an empty aligned section after each, in the original order.
    if marker in args:
        raise ValueError("alignment marker already present")
    linked, inputs = [], {}
    for arg in args:
        linked.append(arg)
        name = os.path.basename(arg)
        if not name.startswith(output + ".") or not name.endswith(".rcgu.o"):
            continue
        unit = name.split(".")[1].split("-")[0]
        if unit == "darcbench" or unit.startswith("darcbench_"):
            if name in inputs:
                raise ValueError("duplicate agent codegen unit")
            inputs[name] = unit
            linked.append(marker)
    if tuple(inputs.values()) != UNITS:
        raise ValueError("unexpected static agent codegen units or link order")
    return [*linked, "-Wl,--print-map"], inputs


def check_layout(lines, inputs, marker):
    # Check the linker's actual addresses before accepting this build.
    # Split only the numeric columns. Build paths may contain spaces.
    boundaries = []
    ranges = {}
    core = []
    for line in lines:
        if ":(.text" not in line:
            continue
        address, _, size, alignment, source = line.strip().split(None, 4)
        path, _, section = source.rpartition(":(")
        if section == SECTION + ")":
            if Path(path).name != Path(marker).name:
                raise ValueError("unexpected code alignment marker")
            if int(size, 16) or int(alignment) != ALIGNMENT or int(address, 16) % ALIGNMENT:
                raise ValueError("wrong agent code alignment marker")
            boundaries.append(int(address, 16))
        unit = inputs.get(os.path.basename(path))
        if unit and int(size, 16) > 0:
            start = int(address, 16)
            end = start + int(size, 16)
            lo, hi = ranges.get(unit, (start, end))
            ranges[unit] = min(lo, start), max(hi, end)
            if unit == "darcbench_core":
                align = int(alignment)
                if align <= 0 or align & (align - 1) or start % align:
                    raise ValueError("invalid core text alignment")
                if core and start < core[-1][0] + core[-1][1]:
                    raise ValueError("overlapping or unordered core text")
                core.append((start, end - start, align))
    if len(boundaries) != len(UNITS) or set(ranges) != set(UNITS):
        raise ValueError("incomplete static agent link map")
    for i, unit in enumerate(UNITS):
        lo, hi = ranges[unit]
        if lo < 0 or (i and lo != boundaries[i - 1]) or not 0 <= boundaries[i] - hi < ALIGNMENT:
            raise ValueError(f"unexpected code placement for {unit}")

    # Compare the shape of the kernel code across builds of the same
    # target. Exclude paths, mangled symbols and absolute link addresses.
    # This does not fingerprint instructions or authorize comparisons.
    base = core[0][0]
    digest = hashlib.sha256(b"darcbench-core-layout/1\n")
    for address, size, alignment in core:
        digest.update(f"{address - base} {size} {alignment}\n".encode("ascii"))
    return len(core), digest.hexdigest()


def main():
    zig = os.environ["DARCBENCH_ZIG"]
    marker = os.environ.get("DARCBENCH_AGENT_BOUNDARY")
    args, inputs = prepare(sys.argv[1:], marker)
    command = [zig, "cc", "-target", os.environ["DARCBENCH_ZIG_TARGET"], *args]
    if not inputs:
        os.execv(zig, command)
    directory = Path(marker).parent
    with (directory / "agent.map").open("x+", encoding="utf-8", errors="surrogateescape") as link_map:
        result = subprocess.run(command, stdout=link_map, check=False)
        if result.returncode:
            raise SystemExit(result.returncode)
        link_map.seek(0)
        count, layout = check_layout(link_map, inputs, marker)
    output = Path(args[args.index("-o") + 1])
    digest = hashlib.sha256(output.read_bytes()).hexdigest()
    (directory / "core-layout").write_text(f"{count} {layout}\n", encoding="ascii")
    (directory / "checked.sha256").write_text(digest, encoding="ascii")


if __name__ == "__main__":
    try:
        main()
    except ValueError as exc:
        sys.exit(f"static link check failed: {exc}")
