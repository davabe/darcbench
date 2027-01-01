#!/usr/bin/env bash
# Builds the static musl binary that field runs and calibration use.
#
# `docs/CALIBRATION-RUNBOOK.md` requires the static musl build - a glibc binary
# built on a modern distribution will not start on Debian 12, and a benchmark
# that has to be compiled per host has its compiler version inside the
# measurement. This script is how that binary is produced, so it is produced the
# same way every time by anyone.
#
# The obstacle is that `rusqlite` compiles SQLite from C, so a *C* cross
# compiler targeting musl is needed. Zig ships one in a single tarball that
# needs no root, which is why it is used here rather than `musl-tools`: a
# release must be buildable by a contributor who cannot install packages, and
# pinning the compiler pins the generated code for the C half of the binary.
#
# Usage:  scripts/build-static.sh [--check] [--json-timing | --characterise] [--target <triple>]
#           --json-timing   build the private JSON timing probe
#           --characterise  build the standalone measurement tool
#           --check   verify the toolchain and exit without building
#           --target  x86_64-unknown-linux-musl (default) or
#                     aarch64-unknown-linux-musl
#
# Both targets are built from an x86-64 host with the same zig. arm64 is a
# cross build rather than a native one on purpose: one pinned compiler for the C
# half of every published binary, instead of a second toolchain whose version
# would have to be pinned and checked separately.
set -euo pipefail

CHECK_ONLY=0
PROGRAM=agent
TARGET="x86_64-unknown-linux-musl"
while [ $# -gt 0 ]; do
    case "$1" in
        --check) CHECK_ONLY=1 ;;
        --json-timing|--characterise)
            [ "$PROGRAM" = agent ] || { echo "select only one diagnostic" >&2; exit 2; }
            PROGRAM="${1#--}"
            ;;
        --target)
            [ $# -ge 2 ] || { echo "--target needs a value" >&2; exit 2; }
            TARGET="$2"
            shift
            ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

case "$TARGET" in
    x86_64-unknown-linux-musl) ARCH="x86_64" ;;
    aarch64-unknown-linux-musl) ARCH="aarch64" ;;
    *) echo "unsupported target: $TARGET (x86_64- or aarch64-unknown-linux-musl)" >&2; exit 2 ;;
esac
# zig's spelling of the same target, and the env-var spelling cargo and cc-rs
# derive from the rust triple.
ZIG_TARGET="$ARCH-linux-musl"
TRIPLE_ENV="$(echo "$TARGET" | tr 'a-z-' 'A-Z_')"
TRIPLE_CC="$(echo "$TARGET" | tr '-' '_')"

ZIG_VERSION="0.16.0"
ZIG_SHA256="70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00"
ZIG_URL="https://ziglang.org/download/${ZIG_VERSION}/zig-x86_64-linux-${ZIG_VERSION}.tar.xz"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$ROOT"
export LC_ALL=C
# Kept out of `target/`, which `cargo clean` empties - re-downloading a 52 MB
# toolchain because someone cleaned a build directory is a poor trade.
TOOLS="${DARCBENCH_TOOLCHAIN_DIR:-$ROOT/.toolchain}"
mkdir -p "$TOOLS"
TOOLS="$(cd "$TOOLS" && pwd -P)"
archive="$TOOLS/zig-x86_64-linux-$ZIG_VERSION.tar.xz"
# Extract the checksum-pinned archive into a private directory, even when
# an older extracted compiler is present.
probe="$(mktemp -d "$TOOLS/build.XXXXXXXX")"
trap 'rm -rf -- "$probe"' EXIT
ZIG_DIR="$probe/zig-x86_64-linux-$ZIG_VERSION"
SHIM_DIR="$probe/shim"
# cc-rs derives this name from the target triple and will accept nothing else.
SHIM="$SHIM_DIR/$ARCH-linux-musl-gcc"

say() { printf '\033[1m%s\033[0m\n' "$*"; }

pinned="$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)"
[ "$(rustc --version | cut -d' ' -f2)" = "$pinned" ] || {
    echo "the active compiler does not match pinned Rust $pinned" >&2
    exit 1
}

if ! rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
    say "installing the $TARGET std"
    rustup target add "$TARGET"
fi

if [ -f "$archive" ]; then
    cp -- "$archive" "$probe/zig.tar.xz"
else
    say "fetching zig $ZIG_VERSION"
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 \
        "$ZIG_URL" -o "$probe/zig.tar.xz"
fi

# Verify the private copy that tar will read. Never execute cached binaries.
actual="$(sha256sum < "$probe/zig.tar.xz" | cut -d' ' -f1)"
[ "$actual" = "$ZIG_SHA256" ] || {
    echo "bad checksum for $archive; remove it and retry" >&2
    exit 1
}
tar --no-same-owner -xf "$probe/zig.tar.xz" -C "$probe"
if [ ! -f "$archive" ]; then
    mv -T -- "$probe/zig.tar.xz" "$archive"
fi
[ "$("$ZIG_DIR/zig" version)" = "$ZIG_VERSION" ] || {
    echo "zig did not report the pinned version" >&2
    exit 1
}

mkdir "$SHIM_DIR"
export DARCBENCH_ZIG="$ZIG_DIR/zig" DARCBENCH_ZIG_TARGET="$ZIG_TARGET"
unset DARCBENCH_AGENT_BOUNDARY
install -m 0700 "$ROOT/scripts/static-linker.py" "$SHIM"

# Proves the shim links a static binary before a five-minute build depends on
# it. A toolchain that is subtly wrong is much cheaper to find here.
printf 'int main(void){return 0;}\n' > "$probe/probe.c"
"$SHIM" "$probe/probe.c" -o "$probe/probe"
file -b -- "$probe/probe" | grep -q "statically linked" || {
    echo "the shim produced a dynamically linked binary; the toolchain is wrong" >&2
    exit 1
}
say "toolchain ok: zig $("$ZIG_DIR/zig" version), static link confirmed"

if [ "$CHECK_ONLY" = 1 ]; then
    exit 0
fi

# `link-self-contained=no` because rust ships its own musl startup objects and
# zig ships musl too: with both, `_start_c` is defined twice and the link fails.
export PATH="$SHIM_DIR:$PATH"
export "CC_${TRIPLE_CC}=$SHIM"
export "CARGO_TARGET_${TRIPLE_ENV}_LINKER=$SHIM"
# Registry paths occur in panic locations even with debug symbols stripped.
# Give rustc stable source names and keep spaces inside a single argument.
# With --target these flags apply only to the target, including dependencies.
export CARGO_HOME
CARGO_HOME="$(realpath -m -- "${CARGO_HOME:-$HOME/.cargo}")"
case "$ROOT$CARGO_HOME" in
    *$'\x1f'*) echo "build paths cannot contain Cargo's argument separator" >&2; exit 1 ;;
esac
unset RUSTFLAGS
printf -v CARGO_ENCODED_RUSTFLAGS '%s\x1f%s\x1f%s\x1f%s' \
    -C link-self-contained=no \
    "--remap-path-prefix=$ROOT=darcbench" \
    "--remap-path-prefix=$CARGO_HOME/registry/src=cargo/registry/src"
export CARGO_ENCODED_RUSTFLAGS

say "building $TARGET"
# `--locked`: a static binary is what gets published and what calibration runs,
# so it is built from the committed lockfile, never from whatever the registry
# would resolve today.
if [ "$PROGRAM" = json-timing ]; then
    # Match the agent's libc, link mode and allocator. Never collect on the builder.
    build=(-p darcbench-modules --example json-timing)
    BIN="$ROOT/target/$TARGET/release/examples/json-timing"
    smoke=--check
elif [ "$PROGRAM" = characterise ]; then
    build=(-p darcbench-characterise)
    BIN="$ROOT/target/$TARGET/release/darcbench-characterise"
    smoke=--help
else
    # An empty retained input section rounds up the location of the next
    # crate's code. No runtime instructions, dispatch or benchmark branches.
    export DARCBENCH_AGENT_BOUNDARY="$probe/boundary.o"
    cat > "$probe/boundary.s" <<'ASM'
.section .text.darcbench_boundary,"axR",%progbits
.balign 4096
.section .note.GNU-stack,"",%progbits
ASM
    "$DARCBENCH_ZIG" cc -target "$ZIG_TARGET" -c "$probe/boundary.s" -o "$DARCBENCH_AGENT_BOUNDARY"
    build=(-p darcbench-agent)
    BIN="$ROOT/target/$TARGET/release/darcbench"
    smoke=--version
fi
cargo build --release --locked --target-dir "$ROOT/target" --target "$TARGET" "${build[@]}"

if [ "$PROGRAM" = agent ]; then
    [ -s "$probe/checked.sha256" ] || {
        echo "missing static agent link map check" >&2
        exit 1
    }
    expected="$(cat "$probe/checked.sha256")"
    [[ "$expected" == "$(sha256sum < "$BIN" | cut -d' ' -f1)" ]] || {
        echo "the static agent does not match the checked link map" >&2
        exit 1
    }
    say "verified 4 KiB code boundaries for all seven project crates"
    if ! read -r count layout rest < "$probe/core-layout" ||
        [[ ! "$count" =~ ^[1-9][0-9]*$ || ! "$layout" =~ ^[0-9a-f]{64}$ || -n "$rest" ]]; then
        echo "missing or malformed kernel layout digest" >&2
        exit 1
    fi
    printf 'darcbench-core-layout/1 target=%s sections=%s sha256=%s\n' "$TARGET" "$count" "$layout"
fi

file -b -- "$BIN" | grep -q "statically linked" || {
    echo "the built binary is not statically linked" >&2
    exit 1
}
# A cross build that silently produced a host binary would pass every other
# check here and fail only on the machine it was shipped to.
case "$ARCH" in
    x86_64) EXPECT_ARCH="x86-64" ;;
    aarch64) EXPECT_ARCH="ARM aarch64" ;;
esac
file -b -- "$BIN" | grep -q "$EXPECT_ARCH" || {
    echo "the built binary is not $EXPECT_ARCH: $(file -b "$BIN")" >&2
    exit 1
}
# Guard the paths this script controls, including C sources and the linker.
python3 - "$BIN" "$CARGO_HOME/registry/src" "$ROOT/crates" "$ROOT/target" "$probe" <<'PY'
import os
from pathlib import Path
import sys

binary = Path(sys.argv[1]).read_bytes()
for path in sys.argv[2:]:
    if os.fsencode(path) + b"/" in binary:
        raise SystemExit("the static binary contains a local build path")
PY

# The hash goes in the bundle as `agent_build_hash`, so it is the thing that
# says two results came from the same code. Printed here so a release never has
# to guess it.
say "built $(stat -c%s "$BIN") bytes"
sha256sum "$BIN"
# The binary is only run when it can be: an arm64 build on an x86-64 host is
# checked by `file` above and executed by whoever has the hardware (or qemu).
if [ "$ARCH" = "$(uname -m)" ]; then
    "$BIN" "$smoke"
fi
