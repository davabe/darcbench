#!/usr/bin/env bash
# Build a new package or reconstruct one on a clean native runner.
# Usage: scripts/package-static.sh build TARGET VERSION OUTPUT
#        scripts/package-static.sh verify TARGET VERSION OUTPUT INCOMING
set -euo pipefail
export LC_ALL=C
umask 022
if [[ ( $# != 4 || $1 != build ) && ( $# != 5 || $1 != verify ) ]]; then
    echo "Expected build TARGET VERSION OUTPUT or verify TARGET VERSION OUTPUT INCOMING" >&2
    exit 2
fi
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
target="$2"
version="$3"
case "$target" in
    x86_64-unknown-linux-musl|aarch64-unknown-linux-musl) ;;
    *) echo "Unsupported packaging target" >&2; exit 2 ;;
esac
"$root/scripts/release-notes.sh" --check-workspace -- "$version" > /dev/null
name="darcbench-v$version-$target"
mkdir -- "$4"
out="$(cd -- "$4" && pwd -P)"
mkdir -m 0755 "$out/$name"
notices=(COMPONENTS.cdx.json RUST-COPYRIGHT.html THIRD-PARTY-NOTICES.txt)
if [[ $1 == build ]]; then
    binary="$root/target/$target/release/darcbench"
    [[ -f "$binary" && -s "$binary" && ! -L "$binary" ]]
    install -m 0755 "$binary" "$out/$name/darcbench"
    temporary="$(mktemp -d)"
    trap 'rm -rf -- "$temporary"' EXIT
    python3 -I "$root/scripts/third-party.py" "$target" "$temporary/inputs"
    for member in "${notices[@]}"; do
        install -m 0644 "$temporary/inputs/$member" "$out/$name/$member"
    done
else
    # Never extract archive paths. Only copy named members to fixed files
    # and verify the entire repack before anyone executes the binary.
    archive="$5/$name.tar.gz"
    [[ -f "$archive" && ! -L "$archive" ]]
    for member in darcbench "${notices[@]}"; do
        (ulimit -f 65536; tar -xOzf "$archive" -- "$name/$member") > "$out/$name/$member"
        test -s "$out/$name/$member"
        chmod 0644 "$out/$name/$member"
    done
    chmod 0755 "$out/$name/darcbench"
fi
(cd "$out/$name" && sha256sum "${notices[@]}") | cmp - "$root/distribution/$target.sha256"
install -m 0644 "$root"/{LICENSE,README.md,CHANGELOG.md} "$out/$name/"
install -m 0644 "$root/scripts/"{field-study,verify-field-study,study-field-timing,check-reference,recording,study-cycle-windows}.py \
    "$root/docs/FIELD-STUDY.md" "$out/$name/"
install -m 0644 "$root/docs/experiments/2027-01-02-cycle-windows.md" "$out/$name/CYCLE-WINDOWS.md"
mtime="$(git -C "$root" log -1 --format=%ct)"
tar --format=ustar --sort=name --mtime="@$mtime" --owner=0 --group=0 --numeric-owner \
    -C "$out" -cf - "$name" | gzip -n -9 > "$out/$name.tar.gz"
(cd "$out" && sha256sum "$name/darcbench" > "$name.binary.sha256")
if [[ $1 == verify ]]; then
    cmp "$archive" "$out/$name.tar.gz"
    cmp "$5/$name.binary.sha256" "$out/$name.binary.sha256"
fi
(cd "$out" && sha256sum "$name.tar.gz" > "$target.sha256")
