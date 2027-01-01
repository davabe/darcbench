#!/usr/bin/env bash
# Match each archive against the digest produced after its native test.
# Inputs are two package-* and two tested-* directories from one CI run.
set -euo pipefail
export LC_ALL=C
umask 022
if [[ $# != 3 ]]; then
    echo "Expected VERSION INPUT OUTPUT" >&2
    exit 2
fi
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
version="$1"
input="$2"
out="$3"
"$root/scripts/release-notes.sh" --check-workspace -- "$version" > /dev/null
python3 -I "$root/scripts/check-archive-replay.py" compare "$input"
mkdir -- "$out"
for arch in aarch64 x86_64; do
    target="$arch-unknown-linux-musl"
    name="darcbench-v$version-$target"
    package="$input/package-$target"
    archive="$name.tar.gz"
    install -m 0644 "$package/$archive" "$out/$archive"
    (cd "$out" && sha256sum "$archive") | cmp - "$input/tested-$target/$target.sha256"
    hash="$(tar -xOzf "$out/$archive" -- "$name/darcbench" | sha256sum | cut -d' ' -f1)"
    printf '%s  %s/darcbench\n' "$hash" "$name" | cmp - "$package/$name.binary.sha256"
    printf 'sha256:%s  %s/darcbench\n' "$hash" "$name" >> "$out/AGENT-BUILD-HASHES"
done
cd -- "$out"
sha256sum -- *.tar.gz AGENT-BUILD-HASHES > SHA256SUMS
sha256sum --check --strict SHA256SUMS
