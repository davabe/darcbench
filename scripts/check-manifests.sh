#!/usr/bin/env bash
# Fails if a manifest under benchmarks/ disagrees with what the agent compiles in.
#
# The compiled manifest is authoritative; the JSON files exist so the module
# catalogue can be read and diffed without running the agent. They must not drift.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${DARCBENCH_BIN:-$ROOT/target/release/darcbench}"

if [ ! -x "$BIN" ]; then
  echo "darcbench binary not found at $BIN; build it with: cargo build --release" >&2
  exit 1
fi

STATE="$(mktemp -d -t darcbench-manifest-XXXXXX)"
trap 'rm -rf "$STATE"' EXIT
export DARCBENCH_HOME="$STATE/agent"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost
unset DARCBENCH_TOKEN

PORT="${DARCBENCH_MANIFEST_PORT:-7898}"
"$BIN" serve --port "$PORT" --json >"$STATE/server.json" &
PID=$!
trap 'kill $PID 2>/dev/null || true; rm -rf "$STATE"' EXIT

for _ in $(seq 1 100); do
  kill -0 "$PID" || exit 1
  [ -s "$STATE/server.json" ] && break
  sleep 0.1
done

# Read the actual credential only after our listener has bound. An occupied
# port must fail this test before a client contacts any other service.
python3 - "$STATE/server.json" "$PORT" >"$STATE/auth" <<'PY'
import json, sys, urllib.parse
state = json.load(open(sys.argv[1]))
assert state["listening"] == "127.0.0.1:" + sys.argv[2] and state["loopback_only"]
url = urllib.parse.urlsplit(state["url"])
print("Authorization: Bearer", urllib.parse.parse_qs(url.fragment)["token"][0])
PY
curl -q -fsS --max-time 10 -H "@$STATE/auth" "http://127.0.0.1:$PORT/api/v1/modules" > "$STATE/live.json"

python3 - "$ROOT" "$STATE/live.json" <<'PY'
import json, sys, pathlib
root, live_path = pathlib.Path(sys.argv[1]), sys.argv[2]
live_modules = json.load(open(live_path))["modules"]
live = {}

fields = (
    "version", "title", "purpose", "repetition_policy", "safety_class", "dependencies",
    "max_bytes_written", "max_network_bytes", "cleanup", "validation",
    "limitations", "comparability", "stability_cv_bound",
)
unordered_fields = {"dependencies", "validation", "comparability"}

status = 0
for module in live_modules:
    mid = module["id"]
    if mid in live:
        print(f"compiled registry contains duplicate module '{mid}'", file=sys.stderr)
        status = 1
    live[mid] = module

documented = {}
for path in sorted((root / "benchmarks").rglob("*.json")):
    doc = json.loads(path.read_text())
    mid = doc["id"]
    if doc.get("schema") != "darcbench.module/1":
        print(f"{path}: unsupported or missing module schema {doc.get('schema')!r}",
              file=sys.stderr)
        status = 1
    if mid in documented:
        print(f"{path}: duplicate module '{mid}' (also {documented[mid]})",
              file=sys.stderr)
        status = 1
    documented[mid] = path
    for field in ("dependencies", "comparability"):
        values = doc.get(field) or []
        if len(values) != len(set(values)):
            print(f"{path}: {field} contains duplicate entries", file=sys.stderr)
            status = 1
    if mid not in live:
        print(f"{path}: module '{mid}' is not registered in the agent", file=sys.stderr)
        status = 1
        continue
    for field in fields:
        documented_value = (doc.get("repetitions") or {}).get("kind") \
            if field == "repetition_policy" else doc.get(field)
        compiled_value = live[mid].get(field)
        if field in unordered_fields:
            documented_value = sorted(documented_value or [])
            compiled_value = sorted(compiled_value or [])
        if documented_value != compiled_value:
            print(f"{path}: {field} is {doc.get(field)!r} but the agent reports "
                  f"{live[mid].get(field)!r}", file=sys.stderr)
            status = 1

for mid in live:
    if mid not in documented:
        print(f"module '{mid}' is registered but has no manifest under benchmarks/",
              file=sys.stderr)
        status = 1

# Keep the current-workload table and methodology links bound to the same
# manifests as the API. Historical examples elsewhere may use old versions.
spec = (root / "docs/BENCHMARK-MODULE-SPEC.md").read_text()
methodology = (root / "docs/BENCHMARK-METHODOLOGY.md").read_text()
rows = [line for line in spec.splitlines() if line.startswith("| [`") and "../benchmarks/" in line]
policies = {"adaptive_cpu_memory": "Adaptive", "fixed": "Fixed", "profiled": "Profiled"}

def capacity(n):
    for exponent, suffix in [(30, "GiB"), (20, "MiB"), (10, "KiB")]:
        if n and n % (1 << exponent) == 0:
            return f"{n >> exponent} {suffix}"
    return str(n)

for mid, path in documented.items():
    module = json.loads(path.read_text())
    location = "../" + path.relative_to(root).as_posix()
    version = module["version"]
    row = (f"| [`{mid}`]({location}) | {version} | {policies[module['repetitions']['kind']]} | "
           f"`{module['safety_class']}` | {capacity(module['max_bytes_written'])} | "
           f"{len(module['metrics'])} | {module['stability_cv_bound']:.2f} |")
    if row not in rows:
        print(f"BENCHMARK-MODULE-SPEC.md expected {row}", file=sys.stderr)
        status = 1
    else:
        rows.remove(row)
    link = f"[`{mid}` {version}]({location})"
    if link not in methodology:
        print(f"BENCHMARK-METHODOLOGY.md expected {link}", file=sys.stderr)
        status = 1
for row in rows:
    print(f"BENCHMARK-MODULE-SPEC.md stale or duplicate row {row}", file=sys.stderr)
    status = 1

if status == 0:
    print(f"manifests ok ({len(live)} module(s))")
sys.exit(status)
PY
