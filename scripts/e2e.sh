#!/usr/bin/env bash
# End-to-end validation of the real binary.
#
# Exercises the full path: doctor -> run -> artifacts -> verify -> tamper
# detection -> serve -> API auth -> CSRF -> endurance cycles -> run index,
# comparison and retention -> SSE -> cancel.
#
# Use an isolated development machine. Includes a quick storage workload and
# at least two minutes of CPU load. All preflight protections remain enabled.
set -euo pipefail
umask 077

if [[ $# -gt 2 || ( $# -ge 1 && $1 != --require-dashboard ) ||
      ( $# -eq 2 && $2 != --browser ) ]]; then
  echo "usage: scripts/e2e.sh [--require-dashboard [--browser]]" >&2
  exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${DARCBENCH_BIN:-$ROOT/target/release/darcbench}"
export DARCBENCH_BIN="$BIN"
PORT="${DARCBENCH_E2E_PORT:-7899}"
if [[ ! "$PORT" =~ ^[0-9]{1,5}$ ]] || (( 10#$PORT < 1 || 10#$PORT > 65535 )); then
  echo "invalid test port" >&2
  exit 2
fi
STATE="$(mktemp -d -t darcbench-e2e-XXXXXX)"
export DARCBENCH_HOME="$STATE/agent"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost
unset DARCBENCH_TOKEN DARCBENCH_TICKET

pass=0; fail=0
ok()   { printf '  \033[32mok\033[0m   %s\n' "$1"; pass=$((pass+1)); }
bad()  { printf '  \033[31mFAIL\033[0m %s\n' "$1"; fail=$((fail+1)); }
check(){ if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (expected '$3', got '$2')"; fi; }
# Runs a python assertion block; a failure is reported, never silently skipped.
pycheck(){ local label="$1"; shift; if python3 -I - <<< "$*" 2>"$STATE/pyerr"; then ok "$label"; else bad "$label"; sed 's/^/       /' "$STATE/pyerr" >&2; fi; }
# Runs a command; reports either way.
#
# This exists because `cmd && ok "label"` is a silent skip, not a check. Under
# `set -e` a failure inside a `&&` list does not exit the shell, and with no
# `|| bad` arm nothing is recorded at all: `pass` does not rise, `fail` stays
# at zero, and the final `[ "$fail" -eq 0 ]` reports success for a run in which
# the assertion never held. Five checks were written that way, `darcbench
# verify` among them. Every check must land on `ok` or `bad`.
try(){ local label="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$label"; else bad "$label"; fi; }

cleanup() {
  if [ -n "${SERVE_PID:-}" ]; then
    kill "$SERVE_PID" 2>/dev/null || true
    wait "$SERVE_PID" 2>/dev/null || true
  fi
  rm -rf "$STATE"
}
trap cleanup EXIT

# Keep the original status, including 130 for cancellation. Only emit known
# categories. A bundle can contain identifiers, local paths and free text.
required_run() {
  local file=$1 status=0
  shift
  "$@" > "$file" || status=$?
  if (( status != 0 )); then
    printf 'Required run exited %s\n' "$status" >&2
    python3 -I - "$file" >&2 <<'PY' || echo "Run diagnostic unavailable" >&2
import json,re,sys
def known(value, allowed):
    return value if value in allowed else "unknown"
def memory_stop(bundle, reason):
    # Distinguish a missing or exhausted live reading from an insufficient
    # reserve. The reason itself and exact capacities must stay private.
    fields=re.fullmatch(
        r"Stopped before allocating ([0-9]{1,20}) bytes for memory\.bandwidth\. "
        r"That would exceed the 25% limit with ([0-9]{1,20}) bytes currently available\.",
        reason)
    if not fields:
        return ""
    peak,live=map(int,fields.groups())
    if not live:
        return " live=zero"
    inv=bundle.get("environment",{})
    host=inv.get("memory",{}).get("available_bytes")
    group=inv.get("platform",{}).get("cgroup_mem_available_bytes")
    if type(host) is not int or (group is not None and type(group) is not int):
        return " live=positive"
    start=host if group is None else min(host,group)
    if not 0 < start < 2**64 or not live < 4*peak <= start:
        return " live=inconsistent"
    def band(value):
        for divisor in (256,128,64,32,16,8,4,2):
            if value*divisor <= start:
                return "le-1-"+str(divisor)
        return "gt-half"
    bound="cgroup" if group is not None and group < host else "host"
    return f" bound={bound} initial_slack={band(start-4*peak)} lost={band(start-live)}"
def describe():
    with open(sys.argv[1],"rb") as stream:
        limit=16*1024*1024
        raw=stream.read(limit+1)
    if len(raw)>limit:
        return "Run diagnostic exceeds the size limit"
    bundle=json.loads(raw)
    run=bundle["run"]
    state=known(run.get("state"),("completed","cancelled","failed"))
    last=(bundle["modules"] or [{}])[-1]
    module=known(last.get("module",{}).get("id"),("cpu.mixed","memory.bandwidth","storage.mixed"))
    status=known(last.get("status"),("completed","degraded","cancelled","failed"))
    reason=run.get("stopped_because") or ""
    prefixes=(
        ("Stopped before allocating ", "memory"),
        ("CPU allocation check failed", "cpu-allocation"),
        ("The watchdog stopped the run at the critical limit", "thermal-margin"),
        ("The watchdog stopped the run after ", "thermal-limit"),
        ("The watchdog stopped the run at the load ceiling", "load"),
        ("The run reached its ", "time"),
        ("The watchdog ", "watchdog"),
        ("Another cycle would exceed ", "cycle-memory"),
        ("Insufficient live memory ", "cycle-memory"),
        ("Cannot confirm space for another cycle", "cycle-space"),
    )
    stop=next((label for prefix,label in prefixes if reason.startswith(prefix)),
              "other" if reason else "unspecified")
    info=memory_stop(bundle,reason) if stop=="memory" and module=="memory.bandwidth" else ""
    return f"state={state} last={module} status={status} stop={stop}{info}"
try:
    print(describe())
except (OSError,ValueError,KeyError,IndexError,TypeError,AttributeError,RecursionError):
    print("Run diagnostic unavailable")
PY
    return "$status"
  fi
}

check_required_run() {
  local file="$STATE/refusal.json" message status=0
  message=$(required_run "$file" bash -c 'cat; exit 130' 2>&1 <<'JSON'
{"run":{"state":"cancelled","stopped_because":"Stopped before allocating PRIVATE"},
 "modules":[{"module":{"id":"memory.bandwidth"},"status":"failed","error":"PRIVATE"}]}
JSON
  ) || status=$?
  [[ "$status" == 130 && "$message" == $'Required run exited 130\nstate=cancelled last=memory.bandwidth status=failed stop=memory' ]] || return 1
  status=0
  message=$(required_run "$file" bash -c 'cat; exit 130' 2>&1 <<'JSON'
{"run":{"state":"cancelled","stopped_because":"Stopped before allocating 255 bytes for memory.bandwidth. That would exceed the 25% limit with 993 bytes currently available."},
 "environment":{"memory":{"available_bytes":8192},"platform":{"cgroup_mem_available_bytes":1024,"hostname":"PRIVATE"}},
 "modules":[{"module":{"id":"memory.bandwidth"},"status":"failed"}]}
JSON
  ) || status=$?
  [[ "$status" == 130 && "$message" == $'Required run exited 130\nstate=cancelled last=memory.bandwidth status=failed stop=memory bound=cgroup initial_slack=le-1-256 lost=le-1-32' ]] || return 1
  status=0
  message=$(required_run "$file" bash -c 'echo "{PRIVATE"; exit 1' 2>&1) || status=$?
  [[ "$status" == 1 && "$message" == $'Required run exited 1\nRun diagnostic unavailable' ]]
}

if [ ! -x "$BIN" ]; then
  echo "darcbench binary not found at $BIN" >&2
  echo "build it with: cargo build --release" >&2
  exit 1
fi

echo "DARCBench end-to-end validation"
echo "  binary $BIN"
echo "  state  $STATE"
echo

# --- CLI ------------------------------------------------------------------
echo "CLI"
try "required runs preserve exit status and disclose only fixed diagnostic labels" check_required_run
try "--version" "$BIN" --version
try "generate private, static completion scripts and exercise Bash" python3 -I "$ROOT/scripts/test-completions.py"
pycheck "diagnostics work without new threads and a worker shortage leaves no state" "
import json,os,pathlib,resource,subprocess
binary=os.environ['DARCBENCH_BIN']
home=pathlib.Path(os.environ['DARCBENCH_HOME']).with_name('worker-check')
env=dict(os.environ,DARCBENCH_HOME=str(home),TOKIO_WORKER_THREADS='0')
def isolated_limit():
    # Only this child inherits the limits. A privileged job may be exempt.
    resource.setrlimit(resource.RLIMIT_CORE,(0,0))
    resource.setrlimit(resource.RLIMIT_NPROC,(0,0))
def call(*args):
    return subprocess.run([binary,'--json',*args],capture_output=True,env=env,
                          timeout=60,preexec_fn=isolated_limit)
preview=call('doctor','--profile','quick','--modules','cpu.mixed')
plan=json.loads(preview.stdout)
assert plan['modules']==['cpu.mixed']
assert preview.returncode==(0 if plan['preflight']['passed'] else 2)
for args in [('run','--expect-agent-sha256','0'*64,'--modules','unregistered.module'),
             ('serve','--port','0')]:
    refused=call(*args)
    assert refused.returncode==1 and not refused.stdout and not home.exists()
    # With an exempt account, the invalid request itself prevents work.
    assert any(msg in refused.stderr for msg in
               (b'cannot start the agent workers',b'agent SHA-256 differs',b'port 0 would bind'))
"
AGENT_DIGEST=$(sha256sum < "$BIN" | cut -d' ' -f1)
wrong_digest=$(printf '%064d' 0)
# The unknown module also prevents work if the executable guard regresses.
for action in doctor run; do
  args=("$action" --expect-agent-sha256 "$wrong_digest" --modules unregistered.module)
  if [ "$action" = run ]; then args+=(--force); fi
  status=0
  "$BIN" "${args[@]}" > "$STATE/wrong.out" 2>"$STATE/wrong.err" || status=$?
  if [ "$status" = 1 ] && [ ! -e "$DARCBENCH_HOME" ] && [ ! -s "$STATE/wrong.out" ] &&
      grep -q 'agent SHA-256 differs from --expect-agent-sha256' "$STATE/wrong.err"; then
    ok "$action rejects a different executable before plan resolution"
  else
    bad "$action ignored or misreported the executable check"
  fi
done
if "$BIN" doctor --expect-agent-sha256 "sha256:$AGENT_DIGEST" --json > "$STATE/doctor.json"; then
  ok "doctor --json exits 0"
else
  status=$?
  bad "doctor --json exits 0"
  python3 -I - "$ROOT/scripts/field-study.py" "$STATE/doctor.json" >&2 <<'PY'
from pathlib import Path
import runpy, sys
detail = runpy.run_path(sys.argv[1])["refusal_summary"](Path(sys.argv[2]))
print("Preflight refused" + detail)
PY
  exit "$status"
fi
pycheck "doctor reports workload versions, uncalibrated model, storage wear and zero egress" "
import json
d=json.load(open('$STATE/doctor.json'))
assert set(d['module_versions'])==set(d['modules'])
assert d['module_versions']['cpu.mixed']=='4.0.0'
assert d['scoring_calibrated'] is False, 'model must report itself uncalibrated'
indicators=d['production_indicators']
assert set(indicators)=={'hosting_panel','service_listener'}
assert all(type(x) is bool for x in indicators.values())
assert any(indicators.values()) == any(f['check']=='system.production' for f in d['preflight']['findings'])
md=d['md_raid']
if md is not None:
    assert md['arrays']>0
    assert all(0<=md[key]<=md['arrays'] for key in ('checking','rebuilding','degraded','unknown'))
    assert bool(md.get('mismatch_reports'))==any(f['check']=='storage.md_mismatch' for f in d['preflight']['findings'])
assert d['preflight']['estimated_bytes_written'] > 0, 'storage.mixed must declare the space it needs'
assert d['preflight']['estimated_write_volume_bytes'] > d['preflight']['estimated_bytes_written'], \
    'flash wear must be disclosed and must exceed the one-off space bound'
assert any(f['check']=='storage.wear' and not f['blocking'] for f in d['preflight']['findings']), \
    'a storage run must disclose wear without blocking'
assert d['preflight']['risk'] in ('heavy_load','production_risk'), d['preflight']['risk']
assert d['preflight']['estimated_network_bytes'] == 0, \
    'the default profile must make no outbound connection'
assert not any(f['check'] in ('network.egress','network.readiness') for f in d['preflight']['findings']), \
    'nothing to disclose means nothing to say'
"
pycheck "network preview reports an empty CA store without probing an endpoint" "
import json,os,pathlib,subprocess,tempfile
with tempfile.TemporaryDirectory() as tmp:
    base=pathlib.Path(tmp)
    certs=base/'empty'
    certs.mkdir()
    env=dict(os.environ,SSL_CERT_FILE=str(base/'missing'),SSL_CERT_DIR=str(certs))
    p=subprocess.run([os.environ['DARCBENCH_BIN'],'doctor','--json','--modules','network.transfer'],
                     env=env,capture_output=True,timeout=60)
    assert p.returncode in (0,2)
    result=json.loads(p.stdout)['preflight']
    warning,=[f for f in result['findings'] if f['check']=='network.readiness']
    assert not warning['blocking'] and warning['severity']=='warning'
    assert 'CA certificates' in warning['message'] and tmp not in warning['message']
    assert not pathlib.Path(os.environ['DARCBENCH_HOME']).exists()
"
pycheck "doctor blocks an unsafe state directory without creating any files" "
import json,os,pathlib,subprocess,tempfile
assert not pathlib.Path(os.environ['DARCBENCH_HOME']).exists()
with tempfile.TemporaryDirectory() as d:
    env=dict(os.environ,DARCBENCH_HOME=d)
    cmd=[os.path.abspath(os.environ['DARCBENCH_BIN']),'doctor','--json','--modules','cpu.mixed']
    p=subprocess.run(cmd,cwd=d,env=env,capture_output=True,timeout=60)
    assert p.returncode==2,p.stderr
    doctor=json.loads(p.stdout)
    assert doctor['module_versions']=={'cpu.mixed':'4.0.0'}
    result=doctor['preflight']
    assert not result['passed']
    assert any(f['blocking'] and f['check']=='state.directory' for f in result['findings'])
    assert os.listdir(d)==[]
"

pycheck "run refuses a managed export before creating state or starting work" "
import os,pathlib,subprocess
root=pathlib.Path(os.environ['DARCBENCH_HOME'])
p=subprocess.run([os.environ['DARCBENCH_BIN'],'run','--profile','quick','--modules','cpu.mixed',
                  '--output',root/'export.json','--json'],capture_output=True,timeout=60)
assert p.returncode==1 and b'--output' in p.stderr and not p.stdout and not root.exists()
"
"$BIN" inspect --json > "$STATE/inv.json"
pycheck "inspect redacts identifying fields by default" "
import json
i=json.load(open('$STATE/inv.json'))
assert i['redacted'] is True
assert i['inventory']['platform']['hostname'] == '[redacted]', 'hostname must redact'
assert i['inventory']['cpu']['logical_cpus'] >= 1
d=json.load(open('$STATE/doctor.json'))
c=i['inventory']['cpu']
p=i['inventory']['platform']
assert d['worker_limit']==d['effective_cpus']==c['logical_cpus']
assert d['affinity_cpus']==c.get('affinity_cpu_count')
if c.get('affinity_cpu_ids') and c.get('physical_cores'):
    assert d['affinity_topology']==dict(allowed_cpus=len(c['affinity_cpu_ids']),
        reported_cores=c['physical_cores'], includes_siblings=c['smt_enabled'])
else:
    assert d['affinity_topology'] is None
assert d['proc_stat_cpus']==c.get('proc_stat_cpu_count')
assert d['cgroup_cpu_budgets']==p.get('cgroup_cpu_budgets')
assert d['cgroup_cpu_quota']==p['cgroup_cpu_limit']
capacity=i['memory_capacity']
assert capacity['visible_total_bytes']==i['inventory']['memory']['total_bytes']
assert d['memory_capacity']['cgroup_status']==capacity['cgroup_status']
assert d['memory_capacity']['cgroup_limit_bytes']==capacity['cgroup_limit_bytes']==p['cgroup_mem_limit_bytes']
if capacity['cgroup_status']=='limited' and capacity['cgroup_remaining_bytes'] is not None:
    assert capacity['headroom_bytes']==min(i['inventory']['memory']['available_bytes'],p['cgroup_mem_available_bytes'])
elif capacity['cgroup_status']=='no_visible_limit':
    assert capacity['headroom_bytes']==i['inventory']['memory']['available_bytes']
else:
    assert capacity['headroom_bytes'] is None
"

# --- full run --------------------------------------------------------------
echo
echo "Benchmark run"
required_run "$STATE/run.json" "$BIN" run --expect-agent-sha256 "$AGENT_DIGEST" --profile quick --output "$STATE/extra.json" --json
pycheck "the separate export is private and reproduces the signed result" "
import os,json
with open('$STATE/extra.json') as extra:
    assert os.fstat(extra.fileno()).st_mode & 0o077 == 0
    assert json.load(extra)==json.load(open('$STATE/run.json'))
"
pycheck "run produces a signed, correctly-labelled Partial bundle" "
import json
b=json.load(open('$STATE/run.json'))
assert b['meta']['schema']=='darcbench.bundle/1'
assert b['meta']['build_profile']=='release', 'e2e must run a release build'
assert b['run']['state']=='completed'
assert b['run']['modules']==[m['module'] for m in b['modules']]
assert {m['id']:m['version'] for m in b['run']['modules']}==json.load(open('$STATE/doctor.json'))['module_versions']
got={m['module']['id']: len(m['metrics']) for m in b['modules']}
# Check the signed data even if the separate release coverage gate will fail.
assert len(b['modules'])==len(got)==3
assert got['cpu.mixed']==10 and got['memory.bandwidth']==13
assert 8<=got['storage.mixed']<=10
assert b['scores']['uncalibrated'] is True
assert b['scores']['total_is_standard'] is False, 'the quick profile omits network and web'
assert b['verdict']['state']=='partial'
assert b['signature']['algorithm']=='ed25519'
for mod in b['modules']:
    for m in mod['metrics']:
        assert m['value']>0, m['key']
        assert m['summary']['n']==5, m['key']
        assert m['unit'], m['key']
# Lower latency should rank ahead of higher latency.
directions={m['key']: m['direction'] for mod in b['modules'] for m in mod['metrics']}
assert directions['latency_random.single']=='lower_is_better'
assert directions['sequential_read.single']=='higher_is_better'
workers=b['environment']['cpu']['logical_cpus']
for mod in b['modules']:
    mid=mod['module']['id']
    if mid not in ['cpu.mixed','memory.bandwidth']: continue
    c=mod['context']
    assert c['threads_fixed'] and c['threads']==workers
    assert c['calibration_policy']=='confirm_threshold_v1'
    assert set(c['calibration_probes'])=={m['key'] for m in mod['metrics']}
    for probes in c['calibration_probes'].values():
        assert 1<=len(probes)<=25 and probes[0]['iterations']==1
        for probe in probes:
            times=probe['elapsed_ms']
            assert all(t>0 for t in times)
            if times[0]<c['target_rep_ms']/4:
                assert len(times)==1
            else:
                assert len(times)==(3 if times[1]<c['target_rep_ms']/4 or max(times[:2])>2*min(times[:2]) else 2)
    if mid=='cpu.mixed':
        assert mod['module']['version']=='4.0.0'
        major=int(mod['module']['version'].split('.')[0])
        assert c['darcbench.comparability']['facts']['module.version']==major
        flags=c['isa_dispatch']
        assert c['darcbench.comparability']['facts']['isa_dispatch']==flags
        arch=b['environment']['platform']['architecture']
        if arch=='x86_64':
            assert flags['sha256_acceleration_eligible']==all(flags[k] for k in ['sha','sse2','ssse3','sse4.1'])
        elif arch=='aarch64':
            assert isinstance(flags['sha2'],bool) and not flags['sha256_acceleration_eligible']
    else:
        assert mod['module']['version']=='4.0.0'
        p=c['plan']
        available=b['environment']['memory']['available_bytes']
        remaining=b['environment']['platform'].get('cgroup_mem_available_bytes')
        if remaining is not None:
            available=min(available,remaining)
        assert p['evidence_reserve_bytes'] > 0
        assert p['budget_bytes']==(available-max(available//16,p['evidence_reserve_bytes']))//4
        assert p['multi_bytes_per_thread']*workers==p['multi_bytes_aggregate']
        assert 3*max(p['single_bytes'],p['multi_bytes_aggregate'])==p['peak_alloc_bytes']<=p['budget_bytes']
        preview=json.load(open('$STATE/doctor.json'))['memory_plan']
        domains=c['cache_domains']
        review=c['cache_review']
        assert preview['threads']==workers and preview['cache_domains']==domains
        if domains is None:
            assert review is None and 'darcbench.comparability' not in c
            risk=True
        else:
            facts=c['darcbench.comparability']['facts']
            assert facts['plan.l2_bytes']==p['l2_bytes'] and facts['cache_domains']==domains
            for level in ['l2','last_level']:
                assert sum(row['domains']*row['allowed_cpus'] for row in domains[level])==len(b['environment']['cpu']['affinity_cpu_ids'])
            sizes=sorted([row['size_bytes'] for row in domains['last_level'] for i in range(row['domains'])],reverse=True)
            limit=sum(sizes[:workers])
            l2=max(row['size_bytes'] for row in domains['l2'])
            share=min(row['size_bytes']//min(workers,row['allowed_cpus']) for row in domains['l2'])
            assert review==dict(last_level_domains=len(sizes),largest_llc_bytes=sizes[0],concurrent_llc_bytes=limit,
                largest_l2_bytes=l2,shared_l2_bytes_per_worker=share,single_small=p['single_bytes']<2*max(sizes[0],l2),
                multi_small=p['multi_bytes_per_thread']<2*l2 or p['multi_bytes_aggregate']<2*limit,
                cache_may_spill=p['cache_bytes']>share)
            risk=any(review[k] for k in ('multi_small','single_small','cache_may_spill'))
        signals=[w for w in mod['warnings'] if w['code']=='validation_failed' and w['message'].startswith('Cache domain ')]
        assert len(signals)==int(risk) and (not risk or mod['status']=='degraded')
contexts={m['module']['id']:m['context'] for m in b['modules']}
storage=contexts['storage.mixed']
missing=[]
if contexts['memory.bandwidth']['cache_domains'] is None:
    missing.append('memory.bandwidth/cache_domains')
if storage['filesystem']=='unknown':
    missing.append('storage.mixed/filesystem')
if storage['scratch_mount'] is None:
    missing.append('storage.mixed/scratch_mount')
else:
    assert storage['darcbench.comparability']['facts']['scratch_mount']==storage['scratch_mount']
assert b['run'].get('comparability_not_recorded',[])==missing
cats={c['key'] for c in b['scores']['categories']}
assert {'compute','memory','storage'} <= cats, f'expected compute, memory and storage, got {cats}'
# The storage module writes; the run must leave nothing behind.
import os
scratch = os.path.join('$DARCBENCH_HOME', 'scratch')
leftovers = os.listdir(scratch) if os.path.isdir(scratch) else []
assert not leftovers, f'the storage fixture was not cleaned up: {leftovers}'
"

RUN_DIR=$(find "$DARCBENCH_HOME/runs" -mindepth 1 -maxdepth 1 -type d | head -1)
try "streamed pretty export matches the committed bundle byte for byte" cmp "$STATE/extra.json" "$RUN_DIR/bundle.json"
pycheck "JSON stdout contains exactly one complete compact line" "
import json
raw=open('$STATE/run.json','rb').read()
assert raw.endswith(bytes([10])) and raw.count(bytes([10]))==1
assert json.loads(raw)==json.load(open('$RUN_DIR/bundle.json'))
"
pycheck "QD1 latency ranks match observed counts and any withheld p99" "
import json,math
b=json.load(open('$RUN_DIR/bundle.json'))
storage=next(m for m in b['modules'] if m['module']['id']=='storage.mixed')
assert storage['module']['version']=='4.0.0'
c=storage['context']
mount=c['scratch_mount']
if mount is not None:
    assert set(mount)=={'filesystem','mount_options','super_options','device'}
    assert mount['filesystem']==c['filesystem']
    for key in ('mount_options','super_options'):
        assert mount[key]==sorted(set(mount[key])) and 'rw' in mount[key]
    if mount['device'] is not None:
        device=mount['device']
        assert [d['size_bytes'] for d in b['environment']['storage']['devices'] if d['name']==device['name']]==[device['disk_bytes']]
        if 'raid1' in device:
            assert device['metadata_version']=='1.2'
            legs=device['raid1']
            assert len(legs)==len({m['extent']['name'] for m in legs})==2
            for leg in legs:
                e=leg['extent']
                assert [d['size_bytes'] for d in b['environment']['storage']['devices'] if d['name']==e['name']]==[e['disk_bytes']]
                assert e['start_bytes']+e['size_bytes']<=e['disk_bytes']
                assert device['disk_bytes']<=leg['usable_bytes']<=e['size_bytes']-leg['offset_bytes']
        else:
            assert device['start_bytes']+device['size_bytes']<=device['disk_bytes']
else:
    assert c['filesystem'] in ('unknown','tmpfs','ramfs','hugetlbfs')
withheld=0
for op in ('read','write'):
    row=c['io_counts'][f'random_{op}_4k.qd1']
    n=row['operations_per_repetition']
    assert type(n) is int and 0<n<=row['phase_operation_limit']<=131072
    assert row['synchronous_jobs']==1
    rank=(n*99+99)//100
    assert row['p99_rank']==rank
    key=f'latency_{op}_4k.p99'
    metrics=[m for m in storage['metrics'] if m['key']==key]
    tails=row['tail_observations']
    assert len(tails)==5
    for tail in tails:
        assert math.isfinite(tail['p99_ms']) and tail['p99_ms']>=0
        assert 0<=tail['less']<rank<=tail['less']+tail['equal']<=n
        qs=tail['quantiles']
        assert [q['permille'] for q in qs]==[p for p,k in [(500,2),(950,20),(999,1000)] if n>=k]
        values={990:tail['p99_ms']}
        for q in qs:
            r=(n*q['permille']+999)//1000
            assert q['rank']==r and 0<=q['less']<r<=q['less']+q['equal']<=n
            assert math.isfinite(q['value_ms']) and q['value_ms']>=0
            values[q['permille']]=q['value_ms']
        assert [values[p] for p in sorted(values)]==sorted(values.values())
    if n>=100 and all(t['p99_ms']>0 for t in tails):
        assert len(metrics)==1
        assert [s['value'] for s in metrics[0]['samples']]==[t['p99_ms'] for t in tails]
    else:
        withheld+=1
        assert not metrics and storage['status']=='degraded'
        assert any(w['code']=='validation_failed' and w.get('metric_key')==key for w in storage['warnings'])
assert len(storage['metrics'])==10-withheld
assert '<th>p99.9</th>' in open('$RUN_DIR/report.html').read()
"
for f in bundle.json report.html events.ndjson; do
  if [ -s "$RUN_DIR/$f" ]; then ok "artifact $f written"; else bad "artifact $f missing"; fi
done

pycheck "event stream is gapless, complete and terminal" "
import json
lines=[json.loads(l) for l in open('$RUN_DIR/events.ndjson')]
assert [e['seq'] for e in lines]==list(range(len(lines))), 'event sequence must be gapless'
kinds={e['type'] for e in lines}
for k in ['run.created','run.preflight.completed','module.started','module.sample',
          'module.completed','score.provisional','score.final','report.generated','run.completed']:
    assert k in kinds, 'missing '+k
assert lines[-1]['type']=='run.completed', 'log must end with run.completed, ended with '+lines[-1]['type']
"

pycheck "load, memory and swap peaks reproduce from independently available ticks" "
import json
summary=json.load(open('$RUN_DIR/bundle.json'))['telemetry']
ticks=[e for e in map(json.loads,open('$RUN_DIR/events.ndjson')) if e['type']=='module.telemetry']
assert ticks and len(ticks)==summary['samples']
rss=[e['agent_rss_bytes'] for e in ticks if 'agent_rss_bytes' in e]
assert rss and all(type(n) is int and n>0 and n%1024==0 for n in rss)
assert summary['agent_rss']==dict(samples=len(rss),min_bytes=min(rss),max_bytes=max(rss),
    first_bytes=ticks[0].get('agent_rss_bytes'),last_bytes=ticks[-1].get('agent_rss_bytes'))
for field,key in [('load1','load1'),('memory','mem_used_bytes'),('swap','swap_used_bytes')]:
    valid=[e[key] for e in ticks if e['procfs'][field]]
    assert summary['procfs_samples'][field]==len(valid)
    assert summary[key+'_max']==max(valid,default=0)
    assert all(e[key]==0 for e in ticks if not e['procfs'][field])
assert all(e['procfs']['memory']==(e['mem_total_bytes']>0) for e in ticks)
"

pycheck "CPU counters independently reproduce machine and residual shares" "
import json, math, os
events=[json.loads(l) for l in open('$RUN_DIR/events.ndjson')]
ticks=[e for e in events if e['type']=='module.telemetry']
available=[e for e in ticks if not e.get('cpu_external_unavailable')]
assert available and len(available)==sum('cpu_time' in e for e in ticks)
for e in available:
    t=e['cpu_time']
    assert e['cpu_interval_ticks']>=1 and t['ticks_per_second']==os.sysconf('SC_CLK_TCK')
    busy=100*t['busy_ticks']/t['total_ticks']
    agent=100*t['process_ticks']*10**9/(t['elapsed_ns']*t['online_cpus']*t['ticks_per_second'])
    for k in ['busy','steal','iowait']:
        assert math.isclose(e['cpu_'+k+'_pct'],100*t[k+'_ticks']/t['total_ticks'],abs_tol=1e-11)
    assert math.isclose(e['cpu_external_busy_pct'],max(0,busy-agent),abs_tol=1e-11)
"
try "report carries the uncalibrated banner" grep -q "Provisional scores" "$RUN_DIR/report.html"
pycheck "Quick shows the weights used in its mean and the recorded stability adjustment" "
import json
s=json.load(open('$RUN_DIR/bundle.json'))['scores']
text=open('$RUN_DIR/report.html',encoding='utf-8').read()
assert 'Standard categories 3/5' in text and 'mean weight 44.83%' in text
w=sum(c['weight'] for c in s['categories'])
for c in s['categories']:
    assert 'nominal {:.0f}% · mean weight {:.2f}%'.format(c['weight']*100,c['weight']/w*100) in text
assert 'factor ×{:.4f}'.format(s['stability_multiplier']) in text
assert ('Weak-link cap applied.' in text)==s['weak_link_applied']
"
pycheck "rendered medians, extrema and intervals retain their recorded order" "
import json, re
b=json.load(open('$RUN_DIR/bundle.json'))
metrics=[m for module in b['modules'] for m in module['metrics']]
text=open('$RUN_DIR/report.html',encoding='utf-8').read()
tables=re.findall('<table class=\"metrics\">(.*?)</table>',text,re.S)
rows=[re.findall('<td[^>]*>(.*?)</td>',row,re.S) for table in tables
      for row in re.findall('<tr>(<td>.*?)</tr>',table,re.S)]
assert len(metrics)==len(rows)>0
for m,(key,value,unit,n,cv,lo,hi,ci,evidence) in zip(metrics,rows):
    assert key==m['key'] and int(n)==m['summary']['n']
    raw=[m['value'],m['summary']['min'],m['summary']['max']]+list(m['summary'].get('ci95') or [])
    printed=[float(value),float(lo),float(hi)]+([] if ci=='-' else list(map(float,ci.split(' - '))))
    assert len(printed)==len(raw)
    assert all(abs(a-b)<=0.001*abs(a) for a,b in zip(raw,printed)),(key,raw,printed)
    assert all((a<c)==(b<d) for a,b in zip(raw,printed) for c,d in zip(raw,printed)),(key,raw,printed)
"
if grep -qE 'https?://' "$RUN_DIR/report.html"; then
  bad "report references an external URL"
else
  ok "report is self-contained"
fi

# --- verification -----------------------------------------------------------
echo
echo "Verification"
try "honest bundle verifies" "$BIN" verify "$RUN_DIR/bundle.json"
"$BIN" verify --json "$RUN_DIR/bundle.json" --events "$RUN_DIR/events.ndjson" > "$STATE/audit.json"
pycheck "Quick verification and HTML agree on agent RSS endpoints, range and coverage" "
import json
log=json.load(open('$STATE/audit.json'))['event_log']
assert json.load(open('$STATE/audit.json'))['agent_build_hash']=='sha256:$AGENT_DIGEST'
summary=json.load(open('$RUN_DIR/bundle.json'))['telemetry']
assert log['consistent'] and log['telemetry_recomputed']
assert log['telemetry_ticks']==summary['samples']
assert log['agent_rss']==summary['agent_rss'] and log['agent_rss_by_cycle']==[]
def size(n):
    if n is None:
        return 'unavailable'
    return f'{n>>20} MiB' if n%(1<<20)==0 else f'{n>>10} KiB'
rss=log['agent_rss']
expected=('<th>Agent resident memory</th><td>First tick {}, last tick {}. '
          'Observed range {} to {} ({}/{} ticks).').format(
    size(rss['first_bytes']),size(rss['last_bytes']),size(rss['min_bytes']),size(rss['max_bytes']),
    rss['samples'],log['telemetry_ticks'])
assert expected in open('$RUN_DIR/report.html',encoding='utf-8').read()
"
pycheck "independent evidence agrees with all quick metrics" "
import json
checked=json.load(open('$STATE/audit.json'))
assert checked['signature_valid'] and checked['scores_recomputed_match']
assert checked['score_card_matched'] and checked['score_card_mismatch_field'] is None
unobserved=json.load(open('$STATE/doctor.json'))['memory_plan']['cache_domains'] is None
quick_bundle=json.load(open('$RUN_DIR/bundle.json'))
storage=next(m for m in quick_bundle['modules'] if m['module']['id']=='storage.mixed')
gaps={g['field'] for g in quick_bundle['environment']['gaps']}
mount=storage['context']['scratch_mount']
rows=storage['context']['io_counts']
qd1={op:rows[f'random_{op}_4k.qd1'] for op in ('read','write')}
short={op for op,row in qd1.items() if row['operations_per_repetition']<100}
zero={op for op,row in qd1.items() if any(t['p99_ms']==0 for t in row['tail_observations'])}
assert checked['evidence']==dict(consistent=True, sampled_metrics=33-len(short|zero), summary_only_metrics=0,
    contract_checked_modules=3, unknown_contract_modules=0, missing_comparability_records=int(unobserved)+int(mount is None),
    unresolved_storage_targets=int(mount is None or mount['device'] is None),
    undersampled_storage_tails=len(short),
    changed_comparability_modules=0, cpu_allocation_gaps=0, unresolved_storage_tails=len(zero), unresolved_cache_latencies=0,
    system_inventory_gaps=int('storage.devices' in gaps),
    unresolved_network_paths=0, empty_web_capacity_windows=0, unresolved_web_latencies=0, incomplete_modules=0,
    unattempted_modules=0), checked['evidence']
log=checked['event_log']
assert log['consistent'] and log['telemetry_recomputed']
assert log['signed_prefix']+2==log['events']==sum(1 for _ in open('$RUN_DIR/events.ndjson'))
"
pycheck "the optional completion check follows module status and preserves verification" "
import json,os,subprocess
bundle='$RUN_DIR/bundle.json'
ordinary=json.load(open('$STATE/audit.json'))
assert 'completion' not in ordinary
cmd=[os.environ['DARCBENCH_BIN'],'verify',bundle,'--require-complete','--json']
checked=subprocess.run(cmd+['--events','$RUN_DIR/events.ndjson'],capture_output=True,timeout=30)
data=json.loads(checked.stdout)
policy=data.pop('completion')
assert data==ordinary
modules=json.load(open(bundle))['modules']
first=next((i for i,m in enumerate(modules) if m['status']!='completed'),None)
if first is None:
    assert checked.returncode==0 and policy=={'passed':True,'failure':None}
else:
    assert checked.returncode==4 and policy=={'passed':False,'failure':{
        'reason':'module_status','index':first,'status':modules[first]['status']}}
assert subprocess.run(cmd,capture_output=True,timeout=20).returncode==2
"
# A consistent partial record is useful evidence. Shipping still requires
# both QD1 p99 series on every target, in the original run.
pycheck "Quick release coverage requires 33 metrics and both resolved QD1 p99 series" "
import json
modules=json.load(open('$RUN_DIR/bundle.json'))['modules']
storage=next(m for m in modules if m['module']['id']=='storage.mixed')
rows=storage['context']['io_counts']
counts={op:rows[f'random_{op}_4k.qd1']['operations_per_repetition'] for op in ('read','write')}
assert all(type(n) is int and 0<n<=131072 for n in counts.values())
probes={op:{k:rows[f'random_{op}_4k.qd1'][k] for k in ('probe_batches','probe_elapsed_ns','repetition_selection')} for op in counts}
assert min(counts.values())>=100, ('QD1 operations per repetition',counts,probes)
keys={m['key'] for m in storage['metrics']}
assert all(f'latency_{op}_4k.p99' in keys for op in counts), ('unresolved QD1 p99',counts)
assert {m['module']['id']:len(m['metrics']) for m in modules}=={'cpu.mixed':10,'memory.bandwidth':13,'storage.mixed':10}
evidence=json.load(open('$STATE/audit.json'))['evidence']
assert evidence['sampled_metrics']==33
assert evidence['undersampled_storage_tails']==evidence['unresolved_storage_tails']==0
"
"$BIN" report --diagnostics > "$STATE/diagnostics.json"
try "all eight storage decisions, signed clocks and write counts replay independently" \
  python3 -I "$ROOT/scripts/check-storage.py" "$RUN_DIR" "$STATE/diagnostics.json"
pycheck "the terminal report checks the selected log before printing any measurements" "
import json, os, pathlib, subprocess
root=pathlib.Path('$RUN_DIR')
exe=os.path.abspath(os.environ['DARCBENCH_BIN'])
def call(args,code):
    p=subprocess.run([exe,*args],capture_output=True,timeout=60)
    assert p.returncode==code,p.returncode
    if code: assert not p.stdout
    return p.stdout.decode()
chosen=['report',root.name,'--summary']
text=call(chosen,0)
assert call(['report','--summary'],0)==text
summary=json.load(open('$STATE/audit.json'))
log=summary['event_log']
assert root.name in text and '$AGENT_DIGEST' in text
assert str(log['events'])+' events checked' in text
assert 'signature OK' in text and 'score card OK' in text and 'uncalibrated' in text
assert 'Agent RSS' in text and 'Cycles ' not in text and chr(27) not in text
assert 'Series CV' in text and 'Peak across all cycles' in text
assert 'Variation by category' in (root/'report.html').read_text()
assert ('CPU speedup' in text)==('cpu_scaling' in json.load(open('$STATE/diagnostics.json'))['diagnostics'])
for flag in ['--json','--html','--diagnostics']:
    call(chosen+[flag],2)
call(['--json',*chosen],2)
timeline=['report',root.name,'--timeline']
series=call(timeline,0)
assert series==call(['report','--timeline'],0) and 'Longest gap' in series
raw=call(timeline+['--json'],0)
assert raw==call(['--json','report','--timeline'],0)
assert 'From s' in series and 'Residual' in series and 'RSS MiB' in series and chr(27) not in series
for flag in ['--summary','--html','--diagnostics']:
    call(timeline+[flag],2)
view=json.loads(raw)
assert view['schema']=='darcbench.timeline/1' and view['telemetry_recomputed']
assert view['conditions']==json.load(open('$STATE/diagnostics.json'))['diagnostics']['conditions']
assert view['run_id']==root.name and view['events']==log['events']
assert view['timeline']['ticks']==log['telemetry_ticks']
pathlib.Path('$STATE/timeline.json').write_text(raw)
filtered=timeline+['--external-above','0.25']
peaks=call(filtered,0)
assert 'Residual CPU above 0.25%' in peaks and chr(27) not in peaks
selected=call(filtered+['--json'],0)
pathlib.Path('$STATE/timeline-external.json').write_text(selected)
extra=json.loads(selected)
assert extra['timeline'].pop('external_cpu')['above_pct']==0.25
assert extra==view
for value in ('-1','101','NaN','inf'):
    call(timeline+['--external-above='+value],2)
call(['report',root.name,'--external-above','5'],2)
score=['report',root.name,'--score']
detail=call(score,0)
assert detail==call(['report','--score'],0) and root.name in detail
assert 'Uncalibrated' in detail and 'Geometric mean' in detail and 'Weak-link cap' in detail
assert 'cpu.mixed/integer_sort.multi' in detail and chr(27) not in detail
assert max(map(len,detail.splitlines())) <= 80
exact=call(score+['--json'],0)
assert exact==call(['--json','report','--score'],0)
report=json.loads(exact)
assert report['schema']=='darcbench.score-breakdown/1' and report['telemetry_recomputed']
for k in ('events','run_id','bundle_digest','conditions','profile','local_verdict'):
    assert view[k]==report[k]
assert report['breakdown']['scored_cycle']==0 and report['breakdown']['uncalibrated']
pathlib.Path('$STATE/score.json').write_text(exact)
for flag in ['--summary','--html','--diagnostics','--timeline']:
    call(score+[flag],2)
sheet=['report',root.name,'--sheet']
page=call(sheet,0)
assert page==call(['report','--sheet'],0)
assert page.startswith('<!doctype html>') and report['bundle_digest'] in page
assert 'Uncalibrated' in page and 'Standard categories' in page
assert root.name not in page and '<script' not in page and chr(27) not in page
pathlib.Path('$STATE/sheet.html').write_text(page)
for flag in ['--summary','--html','--diagnostics','--timeline','--score','--json']:
    call(sheet+[flag],2)
call(['--json',*sheet],2)
events=root/'events.ndjson'
saved=events.with_suffix('.saved')
events.rename(saved)
try:
    call(chosen,1)
    call(timeline,1)
    call(score,1)
    call(sheet,1)
    events.symlink_to(saved.name)
    call(chosen,1)
    call(timeline+['--json'],1)
    call(score+['--json'],1)
    call(sheet,1)
    events.unlink()
    events.write_bytes(b'{}\n')
    call(chosen,3)
    call(timeline,3)
    call(timeline+['--json'],3)
    call(score,3)
    call(score+['--json'],3)
    call(sheet,3)
    call(['report',root.name,'--samples','cpu.mixed/integer_sort.multi','--json'],3)
    call(['report','--summary'],3)
finally:
    saved.replace(events)
assert call(chosen,0)==text
assert call(timeline,0)==series
assert call(score,0)==detail
assert call(sheet,0)==page
"
try "timeline agrees with all recorded ticks and signed cycle offsets" \
  python3 -I "$ROOT/scripts/check-timeline.py" "$RUN_DIR" "$STATE/timeline.json"
  python3 -I "$ROOT/scripts/check-timeline.py" "$RUN_DIR" "$STATE/timeline-external.json" 0.25
try "repetitions and each omitted median match the signed metric" \
  python3 -I "$ROOT/scripts/check-samples.py" "$RUN_DIR" "$STATE/samples.json"
try "independent score, ratio, weight and variation checks agree with Quick" \
  python3 -IB "$ROOT/scripts/check-score.py" "$RUN_DIR" --diagnostics "$STATE/diagnostics.json" \
  --breakdown "$STATE/score.json"
pycheck "CPU speedup and sensitivity agree with independent changes to each timed series" "
import json, math, statistics
b=json.load(open('$RUN_DIR/bundle.json'))
m=next(m for m in b['modules'] if m['module']['id']=='cpu.mixed')
workers=m['context']['threads']
cpu=json.load(open('$STATE/diagnostics.json'))['diagnostics'].get('cpu_scaling')
html=open('$RUN_DIR/report.html').read()
eligible=workers>1 and not any(w['code']=='validation_failed' for w in m['warnings'])
assert ('CPU parallel scaling' in html)==eligible
if not eligible:
    assert cpu is None
else:
    assert (cpu['cycles'],cpu['workers'])==(1,workers)
    assert cpu['degraded_cycles']==int(m['status']=='degraded')
    assert cpu.get('affinity_topology')==json.load(open('$STATE/doctor.json'))['affinity_topology']
    values={x['key']:[s['value'] for s in x['samples'] if not s['warmup']] for x in m['metrics']}
    assert len(cpu['kernels'])==5 and {k['key']+'.single' for k in cpu['kernels']}=={k for k in values if k.endswith('.single')}
    def changes(v):
        assert len(v)>=3
        return [statistics.median(v[:i]+[next_value]+v[i+1:]) for i in range(len(v)) for next_value in (min(v),max(v))]
    for k in cpu['kernels']:
        a=values[k['key']+'.single']
        z=values[k['key']+'.multi']
        ratio=statistics.median(z)/statistics.median(a)
        assert all(math.isclose(k[key],ratio,rel_tol=1e-12) for key in ['min_speedup','speedup','max_speedup'])
        assert math.isclose(k['efficiency'],ratio/workers,rel_tol=1e-12)
        perturbed=[x/y for x in changes(z) for y in changes(a)]
        lo,hi=k['speedup_after_one_replacement']
        assert math.isclose(lo,min(perturbed),rel_tol=1e-12) and math.isclose(hi,max(perturbed),rel_tol=1e-12)
"
pycheck "the signed memory plan appears in the offline diagnostics" "
import json
b=json.load(open('$RUN_DIR/bundle.json'))
m=next(m for m in b['modules'] if m['module']['id']=='memory.bandwidth')
c=m['context']
details=json.load(open('$STATE/diagnostics.json'))
assert details['verdict']==json.load(open('$STATE/audit.json'))['verdict']
plan=details['diagnostics']['cycles'][0]['memory_plan']
assert plan['threads']==c['threads'] and plan['domain_check_supported']
for key in ['single_bytes','multi_bytes_per_thread','multi_bytes_aggregate','cache_bytes']:
    assert plan[key]==c['plan'][key]
assert plan['cache_review']==c['cache_review']
html=open('$RUN_DIR/report.html').read()
assert 'Memory working sets' in html and 'Simultaneous LLC' in html
assert ('Incomplete cache coverage' in html)==(c['cache_domains'] is None)
"
pycheck "Quick storage keeps the workload screen separate from the wider diagnostic" "
import json, math, statistics
b=json.load(open('$RUN_DIR/bundle.json'))
m=next(m for m in b['modules'] if m['module']['id']=='storage.mixed')
signed=m['context']['short_run_retention_ratio']
rows=json.load(open('$STATE/diagnostics.json'))['diagnostics']['cycles'][0]['storage_write_windows']
assert len(rows)==len(signed)==5 and set(signed)=={r['key'] for r in rows}
for r in rows:
    key=r['key']
    metric=next(v for v in m['metrics'] if v['key']==key)
    values=[s['value'] for s in metric['samples'] if not s['warmup']]
    assert len(values)==r['repetitions']==5 and (r['workload_width'],r['diagnostic_width'])==(1,2)
    early,late=statistics.median(values[:2]),statistics.median(values[-2:])
    ratio=early/late if key=='latency_fsync.mean' else late/early
    assert r['workload_ratio']==signed[key] and math.isclose(r['diagnostic_ratio'],ratio)
    assert r['threshold_disagreement']==((signed[key]<0.70)!=(ratio<0.70))
    assert r['opposite_directions']==((signed[key]-1)*(ratio-1)<0)
assert 'Storage write windows' in open('$RUN_DIR/report.html').read()
"
head -n -1 "$RUN_DIR/events.ndjson" > "$STATE/incomplete.ndjson"
if "$BIN" verify --json "$RUN_DIR/bundle.json" --events "$STATE/incomplete.ndjson" > "$STATE/truncated.json"; then
  bad "incomplete event stream was accepted"
else
  check "a missing notification rejects an otherwise valid log" "$?" "3"
  pycheck "bundle and event verification are separate checks" "
import json
checked=json.load(open('$STATE/truncated.json'))
assert checked['signature_valid'] and not checked['event_log']['consistent']
"
fi
pycheck "completion stays unassessed if the log has lost its final notification" "
import json,os,subprocess
v=subprocess.run([os.environ['DARCBENCH_BIN'],'verify','--json','--require-complete',
    '$RUN_DIR/bundle.json','--events','$STATE/incomplete.ndjson'],capture_output=True,timeout=30)
report=json.loads(v.stdout)
assert v.returncode==3 and report['signature_valid']
assert report['completion'] is None and not report['event_log']['consistent']
"
try "NO_COLOR=1 accepts a signed bundle" env NO_COLOR=1 "$BIN" verify "$RUN_DIR/bundle.json"

python3 -c "
import json
b=json.load(open('$RUN_DIR/bundle.json')); b['scores']['total']=99999.0
json.dump(b,open('$STATE/tampered-score.json','w'))
b=json.load(open('$RUN_DIR/bundle.json')); b['modules'][0]['metrics'][0]['value']*=10
json.dump(b,open('$STATE/tampered-metric.json','w'))
b=json.load(open('$RUN_DIR/bundle.json'))
json.dump(b,open('$STATE/reordered.json','w'),sort_keys=True)
b['modules'][0]['metrics'][0]['test_annotation']=True
json.dump(b,open('$STATE/unrecorded-field.json','w'))
"
try "a reordered JSON bundle verifies" "$BIN" verify "$STATE/reordered.json"
for t in tampered-score tampered-metric unrecorded-field; do
  if "$BIN" verify "$STATE/$t.json" >/dev/null 2>&1; then
    bad "$t was accepted"
  else
    ok "$t is rejected"
  fi
done

# Carry the secret through a pipe between two unprivileged CLI processes.
# No token or ticket is written to the test log or passed on the command line.
if python3 -I - "$BIN" "$STATE/external" <<'PY'
import json, os, select, subprocess, sys
binary, state = sys.argv[1:]
command = [binary, '--json', '--home', state]
target = subprocess.Popen(command + ['web-target','--bind','127.0.0.1','--tls','--minutes','1'],
                          stdout=subprocess.PIPE, text=True)
try:
    assert select.select([target.stdout], [], [], 15)[0], 'target startup timeout'
    offer = json.loads(target.stdout.readline())
    assert offer['origin'].startswith('127.0.0.1:') and offer['tls'] is True
    driver = subprocess.run(command + ['web-drive','--ticket','-','--shape','requests.small_keepalive',
                                       '--rate','2','--seconds','1','--connections','1'],
                            input=offer['ticket']+'\n',text=True,stdout=subprocess.PIPE,timeout=30,check=True)
    result = json.loads(driver.stdout)
    assert result['tls'] is True, 'web-drive must record the TLS transport'
    assert result['planned_body_bytes']==3*1024 and result['body_limit_bytes']==512*1024**2
    assert target.wait(timeout=15)==0
    verdict = json.loads(target.stdout.readline())
    assert verdict['tls'] is True, 'web-target must record the TLS transport'
    assert verdict['served']==3 and verdict['refused']==0
    assert verdict['reserved_body_bytes']==result['planned_body_bytes']
    assert verdict['report']['protocol']=='darcbench.external/2'
    assert verdict['report']['shapes']==result['shapes']
    assert len(os.listdir(os.path.join(state,'external')))==1
finally:
    if target.poll() is None:
        target.terminate()
        target.wait(timeout=5)
PY
then ok "external TLS requires live consent and reconciles measured and warm-up bodies"
else bad "external TLS consent and report reconciliation"; fi

# --- server -----------------------------------------------------------------
echo
echo "Agent API"
pycheck "a reserved or listening port leaves the owner and agent state untouched" "
import os,pathlib,secrets,socket,subprocess
home=pathlib.Path(os.environ['DARCBENCH_HOME']).with_name('port-conflict')
secret=secrets.token_hex(32)
with socket.socket() as owner:
    owner.bind(('127.0.0.1',0))
    port=str(owner.getsockname()[1])
    for listening in (False,True):
        if listening:
            owner.listen(1)
        attempt=subprocess.run([os.environ['DARCBENCH_BIN'],'serve','--port',port,'--json'],
            env=dict(os.environ,DARCBENCH_HOME=str(home),DARCBENCH_TOKEN=secret),
            capture_output=True,timeout=45)
        assert attempt.returncode==1 and not attempt.stdout
        assert b'could not bind' in attempt.stderr or (listening and b'already has a listener' in attempt.stderr)
        assert secret.encode() not in attempt.stderr and not home.exists()
    owner.settimeout(5)
    with socket.create_connection(owner.getsockname(),timeout=5) as client:
        with owner.accept()[0] as peer:
            peer.sendall(b'x')
            assert client.recv(1)==b'x'
"
pycheck "supervised startup keeps fixed credentials private and accepts the bearer" "
import json,os,secrets,select,subprocess,urllib.request
secret=secrets.token_hex(32)
base='http://127.0.0.1:$PORT/'
credential='$STATE/dashboard.token'
with os.fdopen(os.open(credential,os.O_WRONLY|os.O_CREAT|os.O_EXCL,0o600),'w') as f:
    print(secret,file=f)
for options,env in [(['--json'],dict(os.environ,DARCBENCH_TOKEN=secret)),(['--token-file',credential],os.environ)]:
    # An unbuffered readline keeps subsequent lines available to communicate.
    with subprocess.Popen([os.environ['DARCBENCH_BIN'],'serve','--port','$PORT',*options],
            env=env,bufsize=0,stdout=subprocess.PIPE,stderr=subprocess.PIPE) as service:
        try:
            assert select.select([service.stdout],[],[],45)[0], 'startup timeout'
            line=service.stdout.readline()
            assert secret.encode() not in line and service.poll() is None
            if '--json' in options:
                info=json.loads(line)
                assert info['url']==base and info['token_generated'] is False
            req=urllib.request.Request(base+'api/v1/runs',headers={'Authorization':'Bearer '+secret})
            with urllib.request.urlopen(req,timeout=30) as response:
                assert response.status==200
            if '--json' in options:
                other=os.path.join(os.path.dirname(os.environ['DARCBENCH_HOME']),'second-agent')
                attempt=subprocess.run([os.environ['DARCBENCH_BIN'],'serve','--port','$PORT','--json'],
                    env=dict(env,DARCBENCH_HOME=other),capture_output=True,timeout=45)
                assert attempt.returncode==1 and not attempt.stdout
                assert secret.encode() not in attempt.stderr and not os.path.exists(other)
                with urllib.request.urlopen(req,timeout=30) as response:
                    assert response.status==200
        finally:
            service.terminate()
            rest,err=service.communicate(timeout=45)
        assert service.returncode==0 and secret.encode() not in line+rest and secret.encode() not in err
os.unlink(credential)
"
"$BIN" serve --port "$PORT" --json > "$STATE/serve.json" &
SERVE_PID=$!
B="http://127.0.0.1:$PORT"
for _ in $(seq 1 100); do
  kill -0 "$SERVE_PID" || exit 1
  [ -s "$STATE/serve.json" ] && break
  sleep 0.1
done
TOKEN=$(python3 - "$STATE/serve.json" "$PORT" <<'PY'
import json, sys, urllib.parse
state = json.load(open(sys.argv[1]))
assert state['listening']=='127.0.0.1:'+sys.argv[2] and state['loopback_only']
assert state['token_generated'] is True
url = urllib.parse.urlsplit(state['url'])
assert not url.query
print(urllib.parse.parse_qs(url.fragment)['token'][0])
PY
)
# Only the private directory holds credentials. Pass curl file paths and give
# Python source on stdin so subprocess arguments cannot disclose a bearer.
[[ "$TOKEN" =~ ^[a-f0-9]{64}$ ]] || exit 1
printf 'Authorization: Bearer %s\n' "$TOKEN" > "$STATE/auth"
printf 'url = "%s/api/v1/runs?token=%s"\n' "$B" "$TOKEN" > "$STATE/query-auth"

pycheck "CLI, signed run, executable and public API identify the same build and model" "
import hashlib, json, os, pathlib, platform, subprocess, urllib.request
binary=pathlib.Path(os.environ['DARCBENCH_BIN']).resolve()
doctor=json.load(open('$STATE/doctor.json'))
result=json.load(open('$RUN_DIR/bundle.json'))
meta=result['meta']
with urllib.request.urlopen('$B/api/v1/meta',timeout=10) as response:
    api=json.load(response)
assert meta['agent_build_hash']=='sha256:'+hashlib.sha256(binary.read_bytes()).hexdigest()
assert all(doctor[k]==meta[k] for k in ('agent_build_hash','build_target','build_profile'))
assert not {'agent_build_hash','build_target','build_profile'}.intersection(api)
version=meta['agent_version']
assert subprocess.check_output([binary,'--version'],text=True).strip()=='darcbench '+version
assert version==doctor['agent_version']==api['agent_version']
assert api['bundle_schema']==meta['schema'] and api['protocol']==meta['protocol']
assert api['scoring_model']==doctor['scoring_model']==result['scores']['scoring_model']
assert api['scoring_calibrated'] is doctor['scoring_calibrated'] is False
assert result['scores']['uncalibrated'] is True
assert api['loopback_only'] is api['authentication_required'] is True
target=meta['build_target']
assert target.startswith(platform.machine()+'-') and '-linux-' in target, target
if 'DARCBENCH_EXPECTED_TARGET' in os.environ:
    assert target==os.environ['DARCBENCH_EXPECTED_TARGET'], target
"

# The run above was made by a *previous* process. Every per-run endpoint used to
# resolve only through the in-memory run list, so `serve` listed this run and
# then 404'd its bundle, its report and its event stream. Nothing caught it:
# the SSE and cancellation checks further down both use a run started inside
# this serving process, which is the one case that always worked.
RUN_ID=$(basename "$RUN_DIR")
for ep in "" "/bundle" "/report"; do
  check "serve answers ${ep:-/} for a run from an earlier process" \
    "$(curl -q -s -o /dev/null -w '%{http_code}' -H "@$STATE/auth" "$B/api/v1/runs/$RUN_ID$ep")" "200"
done
pycheck "the historical run retains the original times, module IDs and progress" "
import json, urllib.request
original=json.load(open('$RUN_DIR/bundle.json'))['run']
def fetch(endpoint):
    req=urllib.request.Request('$B/api/v1/runs'+endpoint, headers={'Authorization':'Bearer $TOKEN'})
    return json.load(urllib.request.urlopen(req,timeout=30))
summary=fetch('/$RUN_ID')['summary']
assert summary in fetch('')['runs']
assert summary['created_at']==original['started_at']
assert summary['finished_at']==original['finished_at']
assert summary['modules']==[m['id'] for m in original['modules']]
assert summary['progress']==1.0
"
pycheck "the replayed event stream is the recorded log, gapless and terminal" "
import json, urllib.request
req = urllib.request.Request('$B/api/v1/runs/$RUN_ID/events',
                             headers={'Authorization': 'Bearer $TOKEN'})
body = urllib.request.urlopen(req, timeout=30).read().decode()
seqs, kinds = [], []
for block in body.split('\n\n'):
    for line in block.splitlines():
        if line.startswith('id:'):   seqs.append(int(line[3:].strip()))
        if line.startswith('event:'): kinds.append(line[6:].strip())
assert seqs, 'the replay delivered no events'
assert seqs == list(range(len(seqs))), 'replay must be ordered and gapless'
assert kinds[-1] == 'run.completed', 'replay must end where the log ends, got ' + kinds[-1]
on_disk = sum(1 for _ in open('$RUN_DIR/events.ndjson'))
assert len(seqs) == on_disk, f'replayed {len(seqs)} of {on_disk} recorded events'
"
pycheck "disk SSE resumes after Last-Event-ID and verifies the skipped prefix" "
import http.client, json, shutil
from contextlib import closing
from pathlib import Path
prefix = json.load(open('$RUN_DIR/bundle.json'))['run']['event_count']
def resume(after, endpoint='events'):
    headers = {'Authorization': 'Bearer $TOKEN', 'Last-Event-ID': str(after)}
    with closing(http.client.HTTPConnection('127.0.0.1', int('$PORT'), timeout=30)) as conn:
        conn.request('GET', '/api/v1/runs/$RUN_ID/' + endpoint, headers=headers)
        with conn.getresponse() as response:
            return response.status, response.read()

status, body = resume(prefix - 1)
assert status == 200
assert resume(prefix - 1, 'recording') == (status, body)
assert [int(l[3:]) for l in body.splitlines() if l.startswith(b'id:')] == [prefix, prefix + 1]
events = [json.loads(l[5:]) for l in body.splitlines() if l.startswith(b'data:')]
assert [(e['seq'], e['type']) for e in events] == [(prefix, 'report.generated'), (prefix + 1, 'run.completed')]
assert resume(prefix + 1) == (200, b'')

# The history tab reads every estimate from the signed result. It always
# checks the full recording, even with an SSE cursor on the request.
status, raw = resume(prefix, 'review')
assert status == 200
review = json.loads(raw)
assert review['schema'] == 'darcbench.review/1' and review['run_id'] == '$RUN_ID'
assert review['events'] == prefix + 2 and review['score_reproduced'] is True
assert review['bundle_digest'] == events[0]['bundle_sha256']
assert review.get('cpu_scaling') == json.load(open('$STATE/diagnostics.json'))['diagnostics'].get('cpu_scaling')
assert review['variation'] == json.load(open('$STATE/diagnostics.json'))['diagnostics']['variation']
assert review['conditions'] == json.load(open('$STATE/diagnostics.json'))['diagnostics']['conditions']
cli = json.load(open('$STATE/timeline.json'))
assert all(review[k] == cli[k] for k in cli if k != 'schema')
assert 'environment' not in review and 'scores' not in review
assert len(review['milestones']) <= 300 and len(review['telemetry']) <= 180
assert all(e['type'] == 'module.telemetry' for e in review['telemetry'])
assert all(set(e['result']) == {'module', 'status'} for e in review['milestones'] if e['type'] == 'module.completed')
assert not any(e['type'] == 'module.sample' for e in review['milestones'])
result = json.load(open('$RUN_DIR/bundle.json'))
conditions = review['conditions']
assert conditions['duration_ms'] == result['run']['duration_ms']
assert conditions['workload_profile'] == 'quick' and conditions['cycle_target_minutes'] is None
assert conditions['guard_messages'] == len(result['run'].get('guards_not_enforced', []))
assert bool(conditions['guard_limits']) == bool(conditions['guard_messages'])
assert conditions['stop_notice'] is None
measured = [m for m in result['modules'] if m['status'] in ('completed', 'degraded')]
assert len(measured) == len(review['results']) and measured
for m, r in zip(measured, review['results']):
    assert set(r) == {'module', 'cycle', 'status', 'settings', 'metrics'}
    assert all(r[k] == m[k] for k in ('module', 'cycle', 'status'))
    expected = []
    for metric in m['metrics']:
        short = {k:metric[k] for k in ('key', 'unit', 'direction', 'value')}
        short['summary'] = {k:metric['summary'][k] for k in ('n', 'cv', 'ci95')}
        expected.append(short)
    assert expected == r['metrics']

from urllib.parse import urlencode
samples = json.load(open('$STATE/samples.json'))
query = {k:samples[k] for k in ('module','metric','cycle')}
query['digest'] = review['bundle_digest']
endpoint = 'samples?' + urlencode(query)
status, raw = resume(prefix, endpoint)
assert status == 200 and json.loads(raw) == samples
other = query['digest'][:-1] + ('1' if query['digest'][-1] == '0' else '0')
peak_query = {'digest':query['digest'], 'above':'0.25'}
peak_endpoint = 'peaks?' + urlencode(peak_query)
status, raw = resume(prefix, peak_endpoint)
detail = json.load(open('$STATE/timeline-external.json'))['timeline']
assert status == 200 and json.loads(raw) == {
    'schema':'darcbench.peaks/1', 'run_id':'$RUN_ID', 'bundle_digest':query['digest'],
    'ticks':detail['ticks'], 'duration_ms':detail['duration_ms'], 'external_cpu':detail['external_cpu']
}
for change, code, err in [
    ({'digest':other}, 409, 'recording_changed'),
    ({'digest':''}, 400, 'invalid_peaks'),
    ({'above':'-1'}, 400, 'invalid_peaks'),
    ({'above':'100.1'}, 400, 'invalid_peaks'),
    ({'above':'NaN'}, 400, 'invalid_peaks'),
    ({'above':''}, 400, 'invalid_peaks'),
]:
    status, raw = resume(prefix, 'peaks?' + urlencode(dict(peak_query, **change)))
    assert status == code and json.loads(raw)['code'] == err
    assert 'external_cpu' not in json.loads(raw)
for suffix in ['&token=unused', '&other=field', '&digest=again', '&above=4']:
    assert resume(prefix, peak_endpoint + suffix)[0] == 400
score_endpoint = 'score?' + urlencode({'digest':query['digest']})
status, raw = resume(prefix, score_endpoint)
assert status == 200 and json.loads(raw) == json.load(open('$STATE/score.json'))
sheet_endpoint = 'sheet?' + urlencode({'digest':query['digest']})
status, raw = resume(prefix, sheet_endpoint)
assert status == 200 and raw == Path('$STATE/sheet.html').read_bytes()
for digest, code, err in [
    (other, 409, 'recording_changed'),
    ('', 400, 'invalid_digest'),
    (query['digest'][:-1], 400, 'invalid_digest'),
    ('sha256:'+'A'*64, 400, 'invalid_digest'),
]:
    for view in ['score', 'sheet']:
        status, raw = resume(prefix, view + '?' + urlencode({'digest':digest}))
        assert status == code and json.loads(raw)['code'] == err
        assert 'breakdown' not in json.loads(raw) and b'<html' not in raw
for extra in ['&token=unused', '&other=field', '&digest=again']:
    assert resume(prefix, score_endpoint + extra)[0] == 400
    assert resume(prefix, sheet_endpoint + extra)[0] == 400
for change, code, err in [
    ({'digest':other}, 409, 'recording_changed'),
    ({'digest':''}, 400, 'invalid_series'),
    ({'cycle':52}, 404, 'unknown_series'),
    ({'metric':'metric.unknown'}, 404, 'unknown_series'),
]:
    status, raw = resume(prefix, 'samples?' + urlencode(dict(query, **change)))
    assert status == code and json.loads(raw)['code'] == err
    assert 'samples' not in json.loads(raw)

# Keep every ID and the requested tail intact. Only the signed first record changes.
log = Path('$RUN_DIR/events.ndjson')
saved = log.replace('$STATE/original.ndjson')
try:
    with saved.open('rb') as src, log.open('xb') as dst:
        first = json.loads(src.readline())
        first['test_annotation'] = True
        dst.write(json.dumps(first).encode() + b'\n')
        shutil.copyfileobj(src, dst)
    status, body = resume(prefix - 1)
    assert status == 500 and json.loads(body)['code'] == 'event_log_unreadable'
    assert resume(prefix - 1, 'recording') == (status, body)
    status, body = resume(prefix, 'review')
    assert status == 409 and json.loads(body)['code'] == 'review_unavailable'
    assert resume(prefix, endpoint) == (status, body)
    assert resume(prefix, score_endpoint) == (status, body)
    assert resume(prefix, sheet_endpoint) == (status, body)
    assert resume(prefix, peak_endpoint) == (status, body)
finally:
    saved.replace(log)
"
check "a cancel against a finished run is refused as finished" \
  "$(curl -q -s -o /dev/null -w '%{http_code}' -X POST -H "@$STATE/auth" "$B/api/v1/runs/$RUN_ID/cancel")" "409"
check "an unknown run id is still 404"  "$(curl -q -s -o /dev/null -w '%{http_code}' -H "@$STATE/auth" "$B/api/v1/runs/run_$(printf '0%.0s' $(seq 32))/bundle")" "404"

check "healthz is unauthenticated"      "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/healthz")" "200"
check "inventory requires a token"      "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/api/v1/inventory")" "401"
check "recording requires a token" "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/api/v1/runs/$RUN_ID/recording")" "401"
check "review requires a token" "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/api/v1/runs/$RUN_ID/review")" "401"
check "residual CPU peaks require authentication" "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/api/v1/runs/$RUN_ID/peaks")" "401"
check "the samples endpoint requires authentication" "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/api/v1/runs/$RUN_ID/samples")" "401"
check "the score endpoint requires authentication" "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/api/v1/runs/$RUN_ID/score")" "401"
check "the score sheet requires authentication" "$(curl -q -s -o /dev/null -w '%{http_code}' "$B/api/v1/runs/$RUN_ID/sheet")" "401"
curl -q -fsS -o /dev/null -c "$STATE/cookies" -X POST -H "@$STATE/auth" "$B/api/v1/session"
SESSION=$(awk '$6 ~ /^darcbench_session_[0-9a-f]+$/ {print $7}' "$STATE/cookies")
if [[ -n "$SESSION" && "$SESSION" != "$TOKEN" ]]; then ok "session is a separate credential"; else bad "session separation"; fi
printf 'Authorization: Bearer %s\n' "$SESSION" > "$STATE/session-as-bearer"
check "cookie auth reads inventory" "$(curl -q -s -o /dev/null -w '%{http_code}' -b "$STATE/cookies" "$B/api/v1/inventory")" "200"
check "cookie auth reads the entire recording" "$(curl -q -s --max-time 30 -o /dev/null -w '%{http_code}' -b "$STATE/cookies" "$B/api/v1/runs/$RUN_ID/recording")" "200"
check "cookie auth reads the checked review" "$(curl -q -s --max-time 30 -o /dev/null -w '%{http_code}' -b "$STATE/cookies" "$B/api/v1/runs/$RUN_ID/review")" "200"
SCORE_DIGEST=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["bundle_digest"])' "$STATE/score.json")
check "a session reads the same checked score as the CLI" "$(curl -q -s --max-time 30 -o "$STATE/session-score.json" -w '%{http_code}' -b "$STATE/cookies" --get --data-urlencode "digest=$SCORE_DIGEST" "$B/api/v1/runs/$RUN_ID/score")" "200"
pycheck "CLI and session score projections agree" "import json; assert json.load(open('$STATE/score.json'))==json.load(open('$STATE/session-score.json'))"
check "a session reads the checked score sheet" "$(curl -q -s --max-time 30 -o "$STATE/session-sheet.html" -w '%{http_code}' -b "$STATE/cookies" --get --data-urlencode "digest=$SCORE_DIGEST" "$B/api/v1/runs/$RUN_ID/sheet")" "200"
try "CLI and session score sheets agree byte for byte" cmp "$STATE/sheet.html" "$STATE/session-sheet.html"
check "cookie cannot reveal identifying fields" "$(curl -q -fsS -b "$STATE/cookies" "$B/api/v1/inventory?include_sensitive=true" | python3 -c 'import json,sys; print(json.load(sys.stdin)["redacted"])')" "True"
check "loopback bearer can request identifying fields" "$(curl -q -fsS -H "@$STATE/auth" "$B/api/v1/inventory?include_sensitive=true" | python3 -c 'import json,sys; print(json.load(sys.stdin)["redacted"])')" "False"
check "cookie auth cannot start a run" "$(curl -q -s -o /dev/null -w '%{http_code}' -X POST -b "$STATE/cookies" -H 'Content-Type: application/json' -d '{}' "$B/api/v1/runs")" "403"
check "session cannot be replayed as bearer" "$(curl -q -s -o /dev/null -w '%{http_code}' -H "@$STATE/session-as-bearer" "$B/api/v1/inventory")" "401"
curl -q -fsS -H "@$STATE/auth" -H 'Content-Type: application/json' -d '{"profile":"quick"}' "$B/api/v1/preflight" > "$STATE/preview.json"
pycheck "preview discloses quick costs without executing" "
import json
p=json.load(open('$STATE/preview.json'))
assert p['estimated_write_volume_bytes'] > 0
assert p['estimated_network_bytes'] == 0
assert type(p['passed']) is bool
"
"$BIN" doctor --profile standard-local --json > "$STATE/local.json"
curl -q -fsS -H "@$STATE/auth" -H 'Content-Type: application/json' -d '{"profile":"standard_local"}' "$B/api/v1/preflight" > "$STATE/local-api.json"
pycheck "standard-local uses the same local plan in CLI and API" "
import json
d=json.load(open('$STATE/local.json'))
assert d['profile']=='custom' and d['workload_profile']=='standard'
assert d['modules']==['cpu.mixed','memory.bandwidth','storage.mixed','web.static']
p=json.load(open('$STATE/local-api.json'))
assert p['estimated_network_bytes']==d['preflight']['estimated_network_bytes']==0
for key in ('estimated_duration_s','estimated_bytes_written','estimated_write_volume_bytes'):
    assert p[key]==d['preflight'][key] and p[key]>0
"
# Use only the read-only planner for egress tests, even if validation regresses.
for plan in '{"profile":"endurance","modules":["network.transfer"]}' '{"profile":"endurance","duration_minutes":2,"modules":["network.transfer"]}' '{"profile":"quick","modules":["network.transfer","network.transfer"]}'; do
  check "preflight rejects a repeated transfer budget" "$(curl -q -s -o /dev/null -w '%{http_code}' -H "@$STATE/auth" -H 'Content-Type: application/json' -d "$plan" "$B/api/v1/preflight")" "400"
done
for api in runs preflight; do
  # Keep the launch case inert even if the decoder ever ignores unknown
  # fields again. The deliberately unknown profile also blocks scheduling.
  check "$api rejects misspelled limits before planning" "$(curl -q -s -o "$STATE/rejected-$api.json" -w '%{http_code}' -H "@$STATE/auth" -H 'Content-Type: application/json' -d '{"profile":"invalid-plan","durationMinutes":2}' "$B/api/v1/$api")" "422"
  pycheck "$api reports the request format error" "import json; assert json.load(open('$STATE/rejected-$api.json'))['code']=='invalid_run_request'"
  check "$api rejects duplicate modules" "$(curl -q -s -o /dev/null -w '%{http_code}' -H "@$STATE/auth" -H 'Content-Type: application/json' -d '{"profile":"quick","modules":["cpu.mixed","cpu.mixed"]}' "$B/api/v1/$api")" "400"
done
for plan in '{"profile":"standard","module":["cpu.mixed"]}' '{"profile":"endurance","durationMinutes":2}'; do
  check "preflight refuses ambiguous workload scope" "$(curl -q -s -o /dev/null -w '%{http_code}' -H "@$STATE/auth" -H 'Content-Type: application/json' -d "$plan" "$B/api/v1/preflight")" "422"
done
check "query auth cannot start a run"   "$(curl -q -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d '{"profile":"quick"}' --config "$STATE/query-auth")" "403"
check "malformed run id is rejected"    "$(curl -q -s -o /dev/null -w '%{http_code}' -H "@$STATE/auth" "$B/api/v1/runs/..%2f..%2fetc%2fpasswd")" "400"
check "unknown profile is rejected"     "$(curl -q -s -o /dev/null -w '%{http_code}' -X POST -H "@$STATE/auth" -H 'Content-Type: application/json' -d '{"profile":"nonsense"}' "$B/api/v1/runs")" "400"
# The web profile used to resolve to nothing and be refused. It now runs
# `web.static`, so the catalogue is what proves it - starting it here would run
# a second benchmark inside the API phase.
pycheck "the web profile is available and resolves to the web modules" "
import json, urllib.request
req = urllib.request.Request('$B/api/v1/profiles', headers={'Authorization': 'Bearer $TOKEN'})
profiles = {p['key']: p for p in json.load(urllib.request.urlopen(req))['profiles']}
web = profiles['web_only']
assert web['available'] is True, web
assert web['modules'] == ['web.static', 'php.runtime', 'node.runtime'], web['modules']
assert 'web.static' in profiles['standard']['modules'], profiles['standard']['modules']
"

curl -q -fsSI "$B/" > "$STATE/response-headers"
try "CSP header present" grep -qi 'content-security-policy' "$STATE/response-headers"
try "X-Frame-Options DENY" grep -qi 'x-frame-options: DENY' "$STATE/response-headers"

# The SPA also returns 200 for a missing asset. Verify the live entry point,
# relative URLs and actual response types without following links or redirects.
if python3 -I - "$PORT" "$STATE/doctor.json" "${1:-}" "$ROOT/apps/web/dist" <<'PY'
import http.client, json, sys
from html.parser import HTMLParser
from pathlib import Path

def fetch(path, mime):
    conn = http.client.HTTPConnection('127.0.0.1', int(sys.argv[1]), timeout=10)
    try:
        conn.request('GET', path)
        response = conn.getresponse()
        assert response.status == 200, (path, response.status)
        assert response.headers.get_content_type() == mime, (path, response.getheader('Content-Type'))
        body = response.read()
        assert body.strip(), f'empty response for {path}'
        if sys.argv[3] == '--require-dashboard':
            asset = 'index.html' if path == '/' else path.lstrip('/')
            expected = Path(sys.argv[4], asset)
            assert expected.is_file() and not expected.is_symlink(), f'missing build asset {asset}'
            assert body == expected.read_bytes(), f'served bytes differ from tested build for {asset}'
        return body
    finally:
        conn.close()

class EntryPoint(HTMLParser):
    def __init__(self):
        super().__init__()
        self.scripts, self.styles = [], []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == 'script':
            self.scripts.append((attrs.get('type'), attrs.get('src')))
        if tag == 'link' and attrs.get('rel') == 'stylesheet':
            self.styles.append(attrs.get('href'))

bundled = json.load(open(sys.argv[2]))['ui_bundled']
assert type(bundled) is bool
if sys.argv[3] == '--require-dashboard':
    assert bundled, 'the tested agent must embed the full dashboard'
entry = EntryPoint()
entry.feed(fetch('/', 'text/html').decode())
entry.close()
if bundled:
    assert entry.scripts == [('module', './assets/app.js')], entry.scripts
    assert entry.styles == ['./assets/index.css'], entry.styles
    fetch('/assets/app.js', 'text/javascript')
    fetch('/assets/index.css', 'text/css')
else:
    assert entry.scripts == [('module', './__darcbench/fallback.js')], entry.scripts
    fetch('/__darcbench/fallback.js', 'text/javascript')
PY
then ok "the embedded UI serves its linked assets with the correct media types"
else bad "embedded UI or linked assets"; fi

# The network module is checked by inspecting the catalogue, never by running
# it. This script executes on every change; a benchmark suite whose test suite
# pulls megabytes from a third party on every commit is exactly the traffic
# amplifier the threat model forbids.
curl -q -s -H "@$STATE/auth" "$B/api/v1/profiles" > "$STATE/profiles.json"
curl -q -s -H "@$STATE/auth" "$B/api/v1/modules"  > "$STATE/modules.json"
pycheck "quick is egress-free and standard declares its traffic" "
import json
p={e['key']: e for e in json.load(open('$STATE/profiles.json'))['profiles']}
assert 'network.transfer' not in p['quick']['modules'], \
    'the first profile anyone runs must not open an outbound connection'
assert 'network.transfer' not in p['read_only']['modules'], \
    'a profile for sensitive production hosts must not add network traffic'
for key in ('standard','deep'):
    assert 'network.transfer' in p[key]['modules'], key
"
pycheck "the network module declares a real transfer ceiling" "
import json
m={x['id']: x for x in json.load(open('$STATE/modules.json'))['modules']}
n=m['network.transfer']
assert n['safety_class']=='uses_network', n['safety_class']
assert n['max_bytes_written']==0, 'the network module must not write to disk'
assert 0 < n['max_network_bytes'] <= (1<<30), n['max_network_bytes']
assert any('anycast' in l for l in n['limitations']), \
    'the single-provider limitation is a methodology requirement'
assert any('packet loss' in l.lower() for l in n['limitations']), \
    'not measuring packet loss must be declared, not left implied'
"
pycheck "endurance cycles without pulling from a third party" "
import json
p={e['key']: e for e in json.load(open('$STATE/profiles.json'))['profiles']}
assert 'network.transfer' not in p['endurance']['modules'], \
    'cycling the network module for an hour would breach its per-run transfer ceiling'
assert p['endurance']['nominal_minutes'][0] >= 60, p['endurance']['nominal_minutes']
"

# --- endurance -----------------------------------------------------------------
#
# Run with the shortest permitted duration against the cheapest module. The point
# is to exercise the cycle loop, the cycle tagging and the retention computation
# end to end on the real binary - not to spend an hour, which is what the
# profile does in earnest. The minimum-cycles rule is what makes this possible:
# two cycles complete even though the target elapses during the first.
echo
echo "Endurance cycles"
required_run "$STATE/endurance.json" "$BIN" run --profile endurance --duration-minutes 2 --modules cpu.mixed --json
CYCLING_ID=$(python3 -c "import json; print(json.load(open('$STATE/endurance.json'))['run']['run_id'])")
if "$BIN" verify "$STATE/endurance.json" --events "$DARCBENCH_HOME/runs/$CYCLING_ID/events.ndjson" --json > "$STATE/cycle-check.json"; then
  ok "independent replay reconstructs Endurance telemetry and diagnosis"
else
  bad "independent replay rejected Endurance evidence"
fi
pycheck "a cycling run repeats, tags its cycles and reports what it retained" "
import json
b=json.load(open('$STATE/endurance.json'))
assert b['run']['state']=='completed', b['run']['state']
# An overridden duration is never a standard run: it was given less time to decline.
assert b['run']['profile']=='custom', b['run']['profile']
assert b['run']['workload_profile']=='endurance'
assert b['run']['cycle_target_minutes']==2
assert b['run'].get('stopped_because') is None, b['run']['stopped_because']

cycles=[m['cycle'] for m in b['modules']]
assert len(cycles) >= 2, f'a cycling run must complete at least two cycles, got {len(cycles)}'
assert cycles==list(range(len(cycles))), f'cycles must be tagged in order: {cycles}'
windows=b['telemetry']['cycle_windows']
assert [w['cycle'] for w in windows]==cycles
log=json.load(open('$STATE/cycle-check.json'))['event_log']
assert log['consistent'] and log['telemetry_recomputed']
rss=[e.get('agent_rss_bytes') for e in map(json.loads,open('$DARCBENCH_HOME/runs/$CYCLING_ID/events.ndjson')) if e['type']=='module.telemetry']
assert log['telemetry_ticks']==len(rss)==b['telemetry']['samples']
assert log['agent_rss']==b['telemetry']['agent_rss']
assert len(log['agent_rss_by_cycle'])==len(windows)
for w,row in zip(windows,log['agent_rss_by_cycle']):
    series=rss[w['start']:w['end']]
    valid=[n for n in series if n is not None]
    expected=dict(first_bytes=series[0],last_bytes=series[-1],min_bytes=min(valid),max_bytes=max(valid),samples=len(valid)) if valid else None
    assert row==dict(cycle=w['cycle'],ticks=len(series),observed=expected)
end=0
for w in windows:
    assert end <= w['start'] <= w['end'] <= b['telemetry']['samples']
    end=w['end']

s=b['scores']['sustained']
assert s['cycles']==len(cycles), (s['cycles'], len(cycles))
assert s['scored_cycle']==len(cycles)-1, 'scores come from the last cycle, not the opening burst'
assert 0 < s['retention'] < 10, s['retention']
assert s['score'] <= 1000.0, 'the score is capped even when a machine speeds up'
assert s['by_metric'], 'per-metric retention is what localises a decline'

d=b['sustained_diagnosis']
assert d['cause']==('undiagnosed' if s['retention']<0.95 else 'sustained'), d['cause']
assert d['explanation']
assert d['evidence']['samples'] > 0, 'a diagnosis must rest on telemetry actually taken'
"
"$BIN" report "$CYCLING_ID" --diagnostics > "$STATE/within.json"
"$BIN" report "$CYCLING_ID" --summary > "$STATE/within.txt"
"$BIN" report "$CYCLING_ID" --timeline --json > "$STATE/cycling-timeline.json"
"$BIN" report "$CYCLING_ID" --score --json > "$STATE/cycling-score.json"
"$BIN" report "$CYCLING_ID" --sheet > "$STATE/cycling-sheet.html"
pycheck "the printable sheet follows the scored cycle and complete windows" "
import json
sheet=open('$STATE/cycling-sheet.html').read()
source=json.load(open('$STATE/cycling-score.json'))
diag=json.load(open('$STATE/within.json'))['diagnostics']
assert source['bundle_digest'] in sheet and source['run_id'] not in sheet
assert 'Scored cycle <b>%d</b>'%source['breakdown']['scored_cycle'] in sheet
complete=sum(c['complete_for_retention'] for c in diag['cycles'])
assert 'Complete cycles <b>%d of %d</b>'%(complete,diag['observed_cycles']) in sheet
value=diag['aggregate_retention']
printed='unavailable' if value is None else f'{100*value:.2f}%'
assert f'Closing vs opening performance <b>{printed}</b>' in sheet
"
try "each Endurance timeline window matches its recorded ticks" \
  python3 -I "$ROOT/scripts/check-timeline.py" "$DARCBENCH_HOME/runs/$CYCLING_ID" "$STATE/cycling-timeline.json"
try "the last measured Endurance cycle has its own repetitions" \
  python3 -I "$ROOT/scripts/check-samples.py" "$DARCBENCH_HOME/runs/$CYCLING_ID" "$STATE/cycling-samples.json" last
try "independent scoring checks the selected cycle, peaks and retention" \
  python3 -IB "$ROOT/scripts/check-score.py" "$DARCBENCH_HOME/runs/$CYCLING_ID" --diagnostics "$STATE/within.json" \
  --breakdown "$STATE/cycling-score.json"
pycheck "terminal cycle counts and retention match the independent diagnosis" "
import json
d=json.load(open('$STATE/within.json'))['diagnostics']
s=open('$STATE/within.txt').read()
assert 'workload endurance' in s and 'profile custom' in s and 'Within cycles' in s
record=json.load(open('$STATE/endurance.json'))['run']
timing=d['conditions']
assert timing['cycle_target_minutes']==record['cycle_target_minutes']==2
assert timing['duration_ms']==record['duration_ms'] and timing['workload_profile']=='endurance'
delta=record['duration_ms']-120000
assert '2 min requested' in s and ('matched to the millisecond' if not delta else
    f'{abs(delta)/1000:.3f} s '+('below' if delta<0 else 'above')+' target') in s
assert str(d['observed_cycles'])+' observed' in s
value=d['aggregate_retention']
line=next(x for x in s.splitlines() if x.startswith('Retention'))
assert ('unavailable' if value is None else f'{100*value:.2f}%') in line
"
pycheck "Endurance distinguishes within-cycle drift from changes in the cycle medians" "
import json,math,statistics
b=json.load(open('$STATE/endurance.json'))
d=json.load(open('$STATE/within.json'))['diagnostics']
expected={}
for module in b['modules']:
    for metric in module['metrics']:
        values=[s['value'] for s in metric['samples'] if not s['warmup']]
        assert len(values)==5 and min(values)>0
        opening=statistics.median(values[:2])
        closing=statistics.median(values[-2:])
        ratio=opening/closing if metric['direction']=='lower_is_better' else closing/opening
        expected.setdefault('cpu.mixed/'+metric['key'],[]).append(ratio)
assert len(d['metrics'])==len(expected)==10
for metric in d['metrics']:
    ratios=expected[metric['key']]
    summary=metric['within_cycle_retention']
    assert summary['compared_cycles']==len(ratios)
    assert summary['below_floor']==sum(v<0.95 for v in ratios)
    for key,func in [('minimum',min),('median',statistics.median),('maximum',max)]:
        assert math.isclose(summary[key],func(ratios),rel_tol=1e-12)
    assert metric['before_first_complete'] is None
    assert metric['retention']==b['scores']['sustained']['by_metric'][metric['key']]
assert 'Within-cycle retention median' in open('$DARCBENCH_HOME/runs/$CYCLING_ID/report.html').read()
"
pycheck "a non-cycling run claims no retention it did not measure" "
import json
b=json.load(open('$STATE/run.json'))
assert 'sustained' not in b['scores'] or b['scores']['sustained'] is None, \
    'a run never given time to decline has not shown that it would not'
assert b.get('sustained_diagnosis') is None
assert 'cycle_windows' not in b['telemetry']
assert all(m.get('cycle',0)==0 for m in b['modules'])
"

# --- the PHP runtime module ----------------------------------------------------
#
# The interpreter can be unavailable. Check its identity and every retained
# calibration decision on hosts with an approved CLI.
echo
echo "Runtime modules"
if [ -x /usr/bin/php ] || [ -x /usr/local/bin/php ]; then
  "$BIN" run --profile web --modules php.runtime --json > "$STATE/php.json" 2>/dev/null \
    || true
  pycheck "the PHP module measures the interpreter and discloses exactly which one" "
import json
b=json.load(open('$STATE/php.json'))
mods={m['module']['id']: m for m in b['modules']}
assert 'php.runtime' in mods, list(mods)
php=mods['php.runtime']
assert php['status'] in ('completed','degraded'), php['status']
assert php['module']['version']=='2.0.2'
watch=php['context']['resident_watch']
assert watch['limit_bytes']==128 << 20 and watch['interval_ms']==50
assert watch['observations']>=0 and watch['unavailable']>=0
assert 50*(watch['observations']+watch['unavailable'])<=php['duration_ms']
assert php['context']['startup_wait_method'] in ('pidfd_poll','waitid_250us','mixed')

keys={m['key'] for m in php['metrics']}
expected={'json.encode','json.decode','array.ops','template.render','hash.sha256',
          'hash.password','startup.cold'}
assert keys == expected, f'expected {expected}, got {keys}'
assert set(php['context']['calibration'])==expected-{'startup.cold'}
for m in php['metrics']:
    assert m['value'] > 0, m['key']
    assert m['unit'], m['key']

# Check the length and both cost digits in every successful hash instead
# of assuming a speed ratio between unrelated operations.
import math
check=php['context']['bcrypt_check']
assert check['iterations'] > 0 and check['checksum'] == check['iterations']*(60+256*ord('0')+ord('8'))
for s in next(m for m in php['metrics'] if m['key']=='hash.password')['samples']:
    if s['value']>0:
        assert math.isclose(s['value']*s['duration_ms']/1000,check['iterations'],rel_tol=1e-12)
assert next(m for m in php['metrics'] if m['key']=='startup.cold')['direction'] == 'lower_is_better'

# Disclosure is part of the deliverable: a PHP number whose runtime cannot be
# described is not comparable with anything.
d=php['context']['php']
assert d['path'].startswith('/'), d
assert d['version'] and d['sapi'], d
assert 'opcache_enabled' in d and 'zts' in d, d
assert php['context']['bcrypt_cost'] == 8

# The module writes one script and must not leave it behind.
import os, glob
assert not glob.glob(os.path.join('$DARCBENCH_HOME','scratch','*.php')), 'the workload script survived'
"
  try "independent verification of the PHP runtime" "$BIN" verify "$STATE/php.json"
else
  ok "no PHP on this host; the module's own precondition path is unit-tested"
fi

pycheck "the runtime modules are absent from the profile that claims a standard total" "
import json, urllib.request
req = urllib.request.Request('$B/api/v1/profiles', headers={'Authorization': 'Bearer $TOKEN'})
profiles = {p['key']: p for p in json.load(urllib.request.urlopen(req))['profiles']}
for runtime in ('php.runtime', 'node.runtime'):
    assert runtime not in profiles['standard']['modules'], (runtime, profiles['standard']['modules'])
    assert runtime in profiles['web_only']['modules'], (runtime, profiles['web_only']['modules'])
    assert runtime in profiles['deep']['modules'], (runtime, profiles['deep']['modules'])
"

# The Node module refuses a runtime it cannot vouch for, which is the case on
# any host whose Node came from a version manager or a user-unpacked tarball.
# Both outcomes are correct; what must never happen is silence.
"$BIN" run --profile web --modules node.runtime --json > "$STATE/node.json" 2>"$STATE/node.err" || true
pycheck "the Node module either measures its runtime or refuses it with a reason" "
import json
try:
    b=json.load(open('$STATE/node.json'))
except Exception:
    b=None
if b is None or not b.get('modules'):
    err=open('$STATE/node.err').read() + open('$STATE/node.json').read()
    assert 'T-EXEC' in err or 'nvm' in err or 'no Node' in err or 'refused' in err, err[:400]
else:
    node=b['modules'][0]
    keys={m['key'] for m in node['metrics']}
    if node['status'] in ('completed','degraded') and keys:
        expected={'json.stringify','json.parse','ssr.render','crypto.hash','async.fileio',
                  'module.load','startup.cold'}
        assert keys == expected, f'expected {expected}, got {keys}'
        import math, os, subprocess
        context=node['context']
        assert node['module']['version']=='4.0.1' and context['module_tree_size']==64
        watch=node['context']['resident_watch']
        assert watch['limit_bytes']==256 << 20 and watch['interval_ms']==50
        assert watch['observations']>=0 and watch['unavailable']>=0
        assert 50*(watch['observations']+watch['unavailable'])<=node['duration_ms']
        assert context['startup_wait_method'] in ('pidfd_poll','waitid_250us','mixed')
        check=context['module_load_check']
        assert check['iterations']>0 and check['checksum']==check['iterations']*64*48
        io=context['async_fileio']
        probes=io['calibration']
        assert 1<=len(probes)<=14 and all(1<=p['iterations']<=8192 for p in probes)
        assert 1<=io['iterations_per_rep']<=8192 and io['payload_bytes']==4096
        for m in node['metrics']:
            assert m['value']>0 and m['summary']['n']>=3 and m['unit']
            if m['key'] in ('module.load','async.fileio'):
                n=check['iterations'] if m['key']=='module.load' else io['iterations_per_rep']
                for s in m['samples']:
                    if s['value']>0:
                        assert math.isclose(s['value']*s['duration_ms']/1000,n,rel_tol=1e-12)
                if m['key']=='async.fileio':
                    assert io['planned_payload_bytes']==4096*(n*len(m['samples'])+sum(p['iterations'] for p in probes))
        audit=json.loads(subprocess.check_output([os.environ['DARCBENCH_BIN'],'verify','--json','$STATE/node.json']))
        assert audit['signature_valid'] and audit['scores_recomputed_match']
        assert audit['evidence']['contract_checked_modules']==1
        assert audit['evidence']['missing_comparability_records']==0
        d=node['context']['node']
        assert d['path'].startswith('/') and d['version'] and d['v8'], d
        assert d['jitless'] is False, d
        assert node['context']['dependency_install'].startswith('not performed'), node['context']
    else:
        assert node['status']=='failed' and any(s in (node.get('error') or '') for s in ('no Node.js','T-EXEC')), node
"

# --- run index, comparison and retention ---------------------------------------
#
# By this point the state directory holds the quick run and the endurance run,
# both written by processes that have exited - so everything below also proves
# the index survives the process that wrote it, which is the whole point of it
# not living in memory.
echo
echo "Run index"
"$BIN" status --json > "$STATE/status.json"
"$BIN" status --no-color > "$STATE/status.txt"
pycheck "the index lists runs written by processes that have exited" "
import json
status=json.load(open('$STATE/status.json'))
assert status['history_checked'] and not status['state_busy']
runs=status['runs']
text=open('$STATE/status.txt').read()
assert 'MODEL' in text and 'SAVED STATE' in text and '█' not in text
assert all(r['scoring_model'] in text for r in runs)
assert 'provisional' in text
assert len(runs) >= 2, f'expected the quick and endurance runs, got {len(runs)}'
ids=[r['run_id'] for r in runs]
assert len(set(ids))==len(ids), 'a run must appear once'
def finish(r):
    whole,_,frac=r['finished_at'].removesuffix('Z').partition('.')
    return (whole,frac.ljust(9,'0'))
assert runs==sorted(sorted(runs,key=lambda r:r['run_id']),key=finish,reverse=True), 'newest first'
for r in runs:
    assert r['run_id'].startswith('run_'), r['run_id']
    assert r['bundle_digest'].startswith('sha256:'), r['bundle_digest']
    assert r['environment_digest'], 'comparability needs the machine digest'
    assert r['modules'], r
# Named explicitly rather than by position: which runs are newest depends on
# which legs of this script ran, and a comparison test that silently changes
# which two runs it compares tests something different every time it is edited.
quick=json.load(open('$STATE/run.json'))['run']['run_id']
endurance=json.load(open('$STATE/endurance.json'))['run']['run_id']
assert quick in ids and endurance in ids, (quick, endurance, ids)
open('$STATE/ids.txt','w').write(quick + chr(10) + endurance)
"
try "the index is a file under the state directory" test -f "$DARCBENCH_HOME/index.db"
pycheck "the read-only session pages saved runs in exact CLI order without listing an active run" "
from contextlib import closing
import http.client, json
from urllib.parse import urlencode
row, = [s.split() for s in open('$STATE/cookies') if s.startswith('#HttpOnly_')]
cookie = row[5] + '=' + row[6]
def fetch(params, authenticated=True):
    with closing(http.client.HTTPConnection('127.0.0.1', int('$PORT'), timeout=15)) as conn:
        headers = {'Cookie': cookie} if authenticated else {}
        conn.request('GET', '/api/v1/runs?' + urlencode(params), headers=headers)
        with conn.getresponse() as response:
            return response.status, json.loads(response.read())
assert fetch(dict(view='saved'), False)[0] == 401
assert fetch(dict(view='active')) == (200, {'runs': []})
for invalid in [dict(view='saved', limit=0), dict(view='saved', limit=201),
                dict(view='saved', after='invalid'), dict(view='active', limit=1)]:
    code, error = fetch(invalid)
    assert code == 400 and error['code'] == 'invalid_page'
ids = [r['run_id'] for r in json.load(open('$STATE/status.json'))['runs']]
for width in (1, 2, 200):
    seen = []
    params = dict(view='saved', limit=width)
    for _ in range(len(ids)):
        status, page = fetch(params)
        assert status == 200 and page['skipped'] == 0
        assert 0 < len(page['runs']) <= width
        seen.extend(r['run_id'] for r in page['runs'])
        if page['next'] is None:
            break
        params['after'] = page['next']
    assert seen == ids and page['next'] is None
"
pycheck "doctor, interrupted status and verify preserve non-UTF-8 path bytes in JSON" "
import json,os,pathlib,shutil,subprocess,tempfile
source=pathlib.Path('$DARCBENCH_HOME')
executable=os.path.abspath(os.environ['DARCBENCH_BIN'])
def call(home,*args):
    proc=subprocess.run([executable,'--home',home,*args],capture_output=True,timeout=60)
    assert proc.returncode in (0,2,3),proc.returncode
    return json.loads(proc.stdout)
def matches(field,path):
    assert list(field)==['unix_bytes_hex']
    assert bytes.fromhex(field['unix_bytes_hex'])==os.fsencode(path)
with tempfile.TemporaryDirectory(dir='$STATE') as tmp:
    root=pathlib.Path(tmp)
    suffix=os.fsdecode(bytes([255,129]))
    home=root/('test-'+suffix)
    home.mkdir(mode=0o700)
    for entry in ('agent.key','.darcbench-state-v1'):
        shutil.copyfile(source/entry,home/entry)
    partial=home/'runs'/('.'+'$CYCLING_ID'+'.partial')
    partial.mkdir(parents=True,mode=0o700)
    matches(call(home,'doctor','--json','--modules','cpu.mixed')['state_dir'],home)
    status=call(home,'status','--json')
    assert status['history_checked'] and len(status['interrupted'])==1
    matches(status['interrupted'][0]['paths'][0],partial)
    signed=source/'runs'/'$CYCLING_ID'
    copy=root/('result-'+suffix+'.json')
    shutil.copyfile(signed/'bundle.json',copy)
    audit=call(home,'verify','--json',copy,'--events',signed/'events.ndjson')
    assert audit['signature_valid'] and audit['event_log']['consistent']
    matches(audit['path'],copy)
"
pycheck "a status poll during an exclusive operation skips missing history and never rebuilds it" "
import fcntl, json, os, pathlib, shutil, subprocess
source=pathlib.Path('$DARCBENCH_HOME')
copy=pathlib.Path('$STATE')/'status-poll'
copy.mkdir(mode=0o700)
for entry in ('agent.key','.darcbench-state-v1'):
    shutil.copyfile(source/entry,copy/entry)
run=copy/'runs'/'$CYCLING_ID'
run.mkdir(mode=0o700,parents=True)
shutil.copyfile(source/'runs'/run.name/'bundle.json',run/'bundle.json')
db=copy/'index.db'
def call(*args):
    return subprocess.run([os.environ['DARCBENCH_BIN'],'--home',copy,*args],capture_output=True,timeout=15,check=True).stdout
def status():
    return json.loads(call('status','--json'))
for populated in [False,True]:
    with (copy/'.darcbench-state-v1').open() as marker:
        fcntl.flock(marker,fcntl.LOCK_EX|fcntl.LOCK_NB)
        view=status()
        assert view['state_busy'] and not view['history_checked'] and view['interrupted'] is None
        assert len(view['runs'])==int(populated)
        text=call('status','--no-color')
        assert b'cached' in text and b'No completed runs' not in text
        assert db.exists()==populated
    restored=status()
    assert db.exists() and restored['history_checked'] and not restored['state_busy']
    assert restored['interrupted']==[] and restored['runs'][0]['run_id']==run.name
path=run/'bundle.json'
original=path.read_bytes()
import sqlite3
with sqlite3.connect(db) as connection:
    connection.execute(\"UPDATE runs SET modules='invalid'\")
connection.close()
assert status()==restored
assert path.read_bytes()==original
edited=json.loads(original)
edited['run']['duration_ms']+=1
content=json.dumps(edited).encode()
path.write_bytes(content)
view=status()
assert not view['history_checked'] and not view['runs']
text=call('status','--no-color')
assert b'History is incomplete' in text and b'No completed runs' not in text
prune=subprocess.run([os.environ['DARCBENCH_BIN'],'--home',copy,'prune','--confirm','--keep-last','1'],
                     capture_output=True,timeout=15)
assert prune.returncode==2 and b'refusing to delete' in prune.stderr
assert path.read_bytes()==content
path.write_bytes(original)
assert status()==restored
"
pycheck "report uses signed completion order even after a restore" "
import json,os,pathlib,subprocess
runs=json.load(open('$STATE/status.json'))['runs']
latest=next(r['run_id'] for r in runs if r['run_state']=='Completed')
older=next(r['run_id'] for r in reversed(runs) if r['run_id']!=latest)
path=pathlib.Path('$DARCBENCH_HOME')/'runs'/older/'bundle.json'
saved=path.stat()
try:
    os.utime(path,None)
    actual=json.loads(subprocess.check_output([os.environ['DARCBENCH_BIN'],'report','--diagnostics']))
    assert actual['run_id']==latest,(actual['run_id'],latest)
finally:
    os.utime(path,ns=(saved.st_atime_ns,saved.st_mtime_ns))
"

# The quick run and the endurance run: different profiles and different module
# sets, so the comparison has both matched and unmatched metrics to report.
#
# Named `INDEX_A`/`INDEX_B` rather than `A`/`B`: `$B` is the server base URL in
# the phase below, and shadowing it silently pointed every later curl at a run id.
INDEX_A="$(sed -n 1p "$STATE/ids.txt")"; INDEX_B="$(sed -n 2p "$STATE/ids.txt")"
"$BIN" compare "$INDEX_A" "$INDEX_B" --json > "$STATE/compare.json"
"$BIN" compare --scope cross-host "$INDEX_A" "$INDEX_B" --json > "$STATE/compare-hosts.json"
"$BIN" compare "$INDEX_A" "$INDEX_B" --no-color > "$STATE/compare.txt"
try "exported recordings verify both logs and match history under both scopes" \
  python3 -IB "$ROOT/scripts/check-recording-pair.py" \
    "$DARCBENCH_HOME/runs/$INDEX_A" "$DARCBENCH_HOME/runs/$INDEX_B" \
    "$STATE/compare.json" "$STATE/compare-hosts.json"
curl -q -fsS -H "@$STATE/auth" "$B/api/v1/runs/$INDEX_A/compare/$INDEX_B" > "$STATE/compare-api.json"
pycheck "comparison is direction-adjusted and names what it could not match" "
import json
c=json.load(open('$STATE/compare.json'))
assert c['baseline']=='$INDEX_A' and c['candidate']=='$INDEX_B'
assert c['scope']=='same-host'
across=json.load(open('$STATE/compare-hosts.json'))
assert across['scope']=='cross-host'
assert across['inventory_changed'] == (across['baseline_inventory'] != across['candidate_inventory'])
assert not across['comparable'] and any('profile' in r for r in across['incomparable_reasons'])
# Same machine, different profiles: the comparison is produced and labelled.
assert c['comparable'] is False, 'these two runs used different profiles'
assert any('profile' in r for r in c['incomparable_reasons']), c['incomparable_reasons']
assert c['metrics'], 'both runs ran cpu.mixed, so metrics must line up'
for m in c['metrics']:
    assert m['baseline'] > 0 and m['candidate'] > 0, m
    assert m['ratio'] > 0 and m['ratio'] < 100, m
    assert m['unit'], m
# The quick run measured memory and storage too; the endurance run did not.
assert c['unmatched'], 'metrics only one run has must be named, not dropped'
"
pycheck "comparison shows verified context and withholds incompatible percentage changes" "
import json
cli=json.load(open('$STATE/compare.json'))
api=json.load(open('$STATE/compare-api.json'))
text=open('$STATE/compare.txt').read()
assert api['comparability_status']==cli['comparability_status']=='incomparable'
assert api['metrics']==cli['metrics'] and all(m['change_available'] is False for m in api['metrics'])
assert api['web_latency']==cli['web_latency']==dict(baseline=None,candidate=None)
assert 'NOT COMPARABLE' in text and 'n/a' in text
for key in ('incomparable_reasons','comparability_unknown_reasons'):
    assert cli[key]==api[key]
    assert all(reason in text for reason in cli[key])
for side in ('baseline','candidate'):
    info=api[side]
    assert info==cli[side+'_info'] and info['run_id']==cli[side]
    assert info['agent_build_hash']=='sha256:$AGENT_DIGEST' and info['agent_build_hash'] in text
    assert info['scoring_model'] in text and info['uncalibrated']
    assert info['result_state'] in ('partial','self_reported','custom'), info
assert api['candidate']['result_state']=='custom' and api['candidate']['cycle_target_minutes']==2
for row in text.splitlines():
    if 'cpu.mixed/' in row and 'n/a' in row:
        assert '%' not in row
        break
else:
    raise AssertionError('no raw CPU comparison')
"
if "$BIN" compare "$INDEX_A" run_00000000000000000000000000000000 --json > /dev/null 2>&1; then
  bad "comparing an unknown run must fail"
else ok "comparing an unknown run fails cleanly"; fi
if "$BIN" compare not-a-run-id "$INDEX_B" --json > /dev/null 2>&1; then
  bad "a malformed run id must be rejected"
else ok "a malformed run id is rejected"; fi

# Exercise both saved runs after measurement and before pruning the older
# one. Chrome gets only the restricted session. Keep it out of command lines.
if [[ ${2:-} == --browser ]]; then
  if timeout 180 node "$ROOT/apps/web/scripts/check-recording.mjs" \
      "$PORT" "$RUN_ID" "$CYCLING_ID" < "$STATE/cookies"; then
    ok "Chrome checks Quick and Endurance score inputs, peak variation and repetitions"
  else
    bad "Chrome could not review the recordings"
  fi
fi

if "$BIN" prune --json > /dev/null 2>&1; then bad "a prune with no policy must refuse"
else ok "a prune with no policy refuses"; fi
"$BIN" prune --keep-last 1 --json > "$STATE/prune-dry.json"
pycheck "a prune without --confirm reports and deletes nothing" "
import json, os
p=json.load(open('$STATE/prune-dry.json'))
assert p['applied'] is False
assert p['removed'], 'keeping one of several runs must select the rest'
for run_id in p['removed']:
    assert os.path.isdir(os.path.join('$DARCBENCH_HOME','runs',run_id)), \\
        f'{run_id} was deleted by a dry run'
"
if "$BIN" prune --keep-last 0 --json > /dev/null 2>&1; then bad "a policy of zero must refuse"
else ok "a policy of zero refuses"; fi
"$BIN" prune --keep-last 1 --confirm --json > "$STATE/prune.json"
# Re-listed *after* the prune: asserting against the pre-prune listing would
# pass whatever the prune actually did, which is the failure mode this check
# exists to catch.
"$BIN" status --json > "$STATE/status-after-prune.json"
pycheck "a confirmed prune removes the directories and keeps the newest run" "
import json, os
p=json.load(open('$STATE/prune.json'))
assert p['applied'] is True
assert not p['failed'], p['failed']
for run_id in p['removed']:
    assert not os.path.exists(os.path.join('$DARCBENCH_HOME','runs',run_id)), run_id
remaining=json.load(open('$STATE/status-after-prune.json'))['runs']
ids=[r['run_id'] for r in remaining]
assert ids, 'a prune must never empty the directory it was told to keep one of'
for run_id in p['removed']:
    assert run_id not in ids, f'{run_id} was deleted but is still indexed'
"

# --- live run, SSE and cancellation -------------------------------------------
echo
echo "Live run and cancellation"
RID=$(curl -q -s -X POST -H "@$STATE/auth" -H 'Content-Type: application/json' \
      -d '{"profile":"quick"}' "$B/api/v1/runs" \
      | python3 -c "import json,sys; print(json.load(sys.stdin)['run_id'])")
if [ -n "$RID" ]; then ok "run accepted ($RID)"; else bad "the API did not return a run id"; fi

check "concurrent run refused" "$(curl -q -s -o /dev/null -w '%{http_code}' -X POST -H "@$STATE/auth" -H 'Content-Type: application/json' -d '{"profile":"quick"}' "$B/api/v1/runs")" "409"

# Keep all three unbuffered clients connected through the terminal event.
# A timeout, an early EOF or a lost tail used to pass a six-line smoke test.
stream="$B/api/v1/runs/$RID/events"
readers=()
subscribe() {
  local name=$1
  shift
  curl -q -fsSN --max-time 70 -H "@$STATE/auth" "$@" >"$STATE/sse-$name" &
  readers+=("$!")
}
subscribe full "$stream"
subscribe header -H 'Last-Event-ID: 0' "$stream"
subscribe query "$stream?last_event_id=1"
ready=false
for _ in $(seq 1 240); do
  if grep -q '^event: module\.started$' "$STATE/sse-full" 2>/dev/null &&
     grep -q '^event: module\.started$' "$STATE/sse-header" 2>/dev/null &&
     grep -q '^event: module\.started$' "$STATE/sse-query" 2>/dev/null &&
     grep -q '^event: module\.sample$' "$STATE/sse-full" &&
     grep -q '^event: module\.telemetry$' "$STATE/sse-full"; then
    ready=true
    break
  fi
  sleep 0.1
done
check "SSE clients see a live attempt and the full stream has a sample before cancellation" "$ready" true
curl -q -fsS --max-time 15 -X POST -H "@$STATE/auth" "$B/api/v1/runs/$RID/cancel" >/dev/null
for reader in "${readers[@]}"; do
  wait "$reader" || bad "a live SSE transfer failed"
done
for _ in $(seq 1 200); do
  STATE_NOW=$(curl -q -s -H "@$STATE/auth" "$B/api/v1/runs/$RID" \
    | python3 -c "import json,sys; print(json.load(sys.stdin)['summary']['state'])")
  case "$STATE_NOW" in completed|failed|cancelled) break;; esac
  sleep 0.25
done
check "cancellation reaches a terminal state" "$STATE_NOW" "cancelled"
curl -q -fsS -H "@$STATE/auth" "$B/api/v1/runs/$RID" > "$STATE/after-cancel.json"
pycheck "full and resumed live streams match the complete signed cancellation" "
import json
lines=open('$DARCBENCH_HOME/runs/$RID/events.ndjson','rb').read().splitlines()
assert len(lines)>5 and json.loads(lines[-1])['type']=='run.completed'
for name,start in [('full',0),('header',1),('query',2)]:
    wire=open('$STATE/sse-'+name,'rb').read()
    assert wire.endswith(b'\\n\\n'),name
    frames=[block for block in wire[:-2].split(b'\\n\\n') if not block.startswith(b':')]
    assert len(frames)==len(lines)-start,name
    for i,raw in enumerate(lines[start:]):
        event=json.loads(raw)
        assert event['seq']==i+start and event['run_id']=='$RID'
        assert frames[i].split(b'\\n')==[
            b'id: '+str(event['seq']).encode(),
            b'event: '+event['type'].encode(),
            b'data: '+raw,
        ],(name,i+start)
"
pycheck "the signed cancellation preserves every started attempt" "
import json
base='$DARCBENCH_HOME/runs/$RID/'
b=json.load(open(base+'bundle.json'))
live=json.load(open('$STATE/after-cancel.json'))['summary']
assert live['state']=='cancelled' and live['result_state']=='invalid' and live.get('total_score') is None
events=[json.loads(line) for line in open(base+'events.ndjson')]
assert b['run']['state']=='cancelled' and b['verdict']['state']=='invalid'
assert b['signature']['algorithm']=='ed25519'
starts=[e['module'] for e in events if e['type']=='module.started']
assert starts and starts==[m['module'] for m in b['modules']]
stops=[e['module'] for e in events if e['type']=='module.cancelled']
assert stops==[m['module'] for m in b['modules'] if m['status']=='cancelled']
assert all(not m['metrics'] for m in b['modules'] if m['status']=='cancelled')
assert b['telemetry']['samples']==sum(e['type']=='module.telemetry' for e in events)
"
if "$BIN" verify --json "$DARCBENCH_HOME/runs/$RID/bundle.json" \
    --events "$DARCBENCH_HOME/runs/$RID/events.ndjson" > "$STATE/cancel-check.json"; then
  bad "the cancelled run was accepted"
else
  check "a cancellation remains invalid after log verification" "$?" "3"
  curl -q -fsS --max-time 30 -H "@$STATE/auth" "$B/api/v1/runs/$RID/review" > "$STATE/cancel-review.json"
  pycheck "the interrupted run has a consistent log and the same sample counts in the API" "
import json
c=json.load(open('$STATE/cancel-check.json'))
assert c['signature_valid'] and c['event_log']['consistent'] and c['event_log']['telemetry_recomputed']
rows=[]
samples=[]
for line in open('$DARCBENCH_HOME/runs/$RID/events.ndjson'):
    e=json.loads(line)
    if e['type']=='module.sample':
        samples.append(e)
    if e['type'] in ('module.completed','module.failed','module.cancelled'):
        if samples and e['type']!='module.completed':
            last=samples[-1]
            rows.append(dict(module=last['module'],cycle=0,status=e['type'].split('.')[1],
                warmup_events=sum(s['warmup'] for s in samples),
                measured_events=sum(not s['warmup'] for s in samples),
                zero_values=sum(s['value']==0 for s in samples),
                last_seq=last['seq'],last_metric=last['metric_key'],
                last_rep=last['rep'],last_warmup=last['warmup']))
        samples=[]
assert not samples
review=json.load(open('$STATE/cancel-review.json'))
assert review.get('interrupted_streams',[])==rows==c['event_log']['interrupted_streams']
"
fi

pycheck "an interrupted recording keeps its verdict and withholds all scores" "
import json,os,subprocess
p=subprocess.run([os.environ['DARCBENCH_BIN'],'report','$RID','--summary'],capture_output=True,timeout=60)
assert p.returncode==3
t=p.stdout.decode()
assert 'Cancelled' in t and 'Invalid' in t and 'Scores withheld' in t and 'signature OK' in t
streams=json.load(open('$STATE/cancel-check.json'))['event_log']['interrupted_streams']
assert ('Interrupted samples' in t)==bool(streams)
for row in streams[:8]:
    assert ('Last sample #'+str(row['last_seq'])+'   '+row['last_metric']+' rep '+str(row['last_rep'])) in t
assert 'Total' not in t and 'Categories' not in t and 'Stability' not in t
html=subprocess.check_output([os.environ['DARCBENCH_BIN'],'report','$RID','--html'],timeout=60)
assert html.rstrip()==open('$DARCBENCH_HOME/runs/$RID/report.html','rb').read().rstrip()
assert b'Scores withheld' in html and b'Local verification' in html
assert all(key not in html for key in [b'DARCBench Total Score',b'Stability Score',b'Weak-link cap applied'])
cmd=[os.environ['DARCBENCH_BIN'],'report','$RID','--timeline']
text,raw=[subprocess.run(cmd+args,capture_output=True,timeout=60) for args in ([],['--json'])]
assert text.returncode==raw.returncode==3
assert b'for diagnosis only' in text.stdout and b'Total' not in text.stdout
v=json.loads(raw.stdout)
assert v['state']=='cancelled' and v['local_verdict']=='invalid' and 'scores' not in v
assert v['timeline'] is None or v['timeline']['ticks']>0
for flag in ('--sheet','--score'):
    r=subprocess.run([*cmd[:-1],flag],capture_output=True,timeout=60)
    assert r.returncode==3 and not r.stdout
"

# Wait for a real module start so a fast failure at preflight cannot pass.
# Only the child we created receives a signal. Each case has its own state.
if python3 -I - "$BIN" "$STATE" <<'PY'
import hashlib, json, os, pathlib, pty, select, shutil, signal, subprocess, sys, termios, time
binary, root = sys.argv[1:]
expected_hash = 'sha256:' + hashlib.sha256(pathlib.Path(binary).read_bytes()).hexdigest()
command = ['run', '--profile', 'quick', '--modules', 'cpu.mixed']

def cancelled(case, home):
    bundle, = (home/'runs').glob('run_*/bundle.json')
    run = json.loads(bundle.read_bytes())
    assert run['meta']['agent_build_hash'] == expected_hash, case
    assert run['run']['state'] == 'cancelled' and run['verdict']['state'] == 'invalid'
    assert [m['status'] for m in run['modules']] == ['cancelled']
    assert not list((home/'scratch').iterdir())
    checked = subprocess.run([binary, 'verify', '--json', str(bundle), '--events',
                              str(bundle.with_name('events.ndjson'))], stdout=subprocess.PIPE, timeout=90)
    assert checked.returncode == 3
    result = json.loads(checked.stdout)
    assert result['signature_valid'] and result['scores_recomputed_match']
    assert result['evidence']['consistent'] and result['event_log']['consistent']
    assert result['event_log']['telemetry_recomputed']

# Exercise a log-only CLI run from a second terminal. Check the exact ID
# before cancelling and require the same signed evidence as a signal.
home=pathlib.Path(root)/'control'
def control(*args, expected=0):
    reply=subprocess.run([binary,'--home',home,*args],capture_output=True,timeout=10)
    assert reply.returncode==expected, (args[0],reply.returncode)
    if expected:
        assert not reply.stdout
    return reply.stdout
child=subprocess.Popen([binary,'--home',home,*command,'--local-control','--json'],
                       stdout=subprocess.PIPE,stderr=subprocess.PIPE)
try:
    deadline=time.monotonic()+90
    while not list(home.glob('scratch/run_*')):
        assert time.monotonic()<deadline and child.poll() is None
        time.sleep(.05)
    while True:
        current=json.loads(control('status','--live','--json'))
        assert current['schema']=='darcbench.live/1' and not current['cancel_requested']
        if current['module']=='cpu.mixed': break
        assert time.monotonic()<deadline and child.poll() is None
        time.sleep(.05)
    assert current['state']=='running' and current['pass']==1
    assert current['completed_in_pass']==0 and current['planned_per_pass']==1
    rid=current['run_id']
    assert (home/'scratch'/rid).is_dir()
    control('cancel',rid[:-1]+('1' if rid[-1]=='0' else '0'),expected=1)
    assert rid.encode() in control('status','--live','--no-color')
    stop=json.loads(control('cancel',rid,'--json'))
    assert stop['cancel_requested'] and stop['run_id']==rid
    saved,err=child.communicate(timeout=90)
    assert child.returncode==130 and json.loads(saved)['run']['run_id']==rid and b'panicked' not in err
finally:
    if child.poll() is None:
        child.terminate()
        child.wait(timeout=90)
cancelled('control',home)
control('status','--live',expected=1)
control('cancel',rid,expected=1)

# A dropped connection takes the terminal away as well as sending SIGHUP. The
# dashboard and stderr both live on it, and every write to them now fails.
home = pathlib.Path(root) / 'terminal'
child, screen = pty.fork()
if child == 0:
    environ = dict(os.environ, DARCBENCH_HOME=str(home), TERM='xterm-256color')
    for name in ('CI', 'NO_COLOR', 'DARCBENCH_NO_TUI'):
        environ.pop(name, None)
    # A new terminal has no size, and the dashboard needs to know one.
    termios.tcsetwinsize(1, (40, 140))
    os.execve(binary, [binary, *command], environ)
try:
    deadline = time.monotonic() + 90
    shown = b''
    while b'\x1b[?1049h' not in shown or not list(home.glob('scratch/*')):
        assert time.monotonic() < deadline, 'dashboard timeout'
        if select.select([screen], [], [], 0.1)[0]:
            chunk = os.read(screen, 65536)
            if b'\x1b[6n' in chunk:
                os.write(screen, b'\x1b[1;1R')
            shown += chunk
    # Let the module under way report that it has started.
    settled = time.monotonic() + 2
    while time.monotonic() < settled:
        if select.select([screen], [], [], 0.1)[0]:
            os.read(screen, 65536)
finally:
    os.close(screen)
    deadline = time.monotonic() + 90
    while (ended := os.waitpid(child, os.WNOHANG))[0] == 0:
        if time.monotonic() > deadline:
            os.kill(child, signal.SIGTERM)
            deadline += 90
        time.sleep(0.1)
assert os.WIFEXITED(ended[1]), ('terminal', ended)
cancelled('terminal', home)

for case, sig in (('interrupt', signal.SIGINT), ('terminate', signal.SIGTERM),
                  ('hangup', signal.SIGHUP), ('pipe', None)):
    home = pathlib.Path(root) / case
    executable = pathlib.Path(binary)
    if case == 'terminate':
        # Simulate an atomic upgrade using a private executable copy only.
        executable = pathlib.Path(root) / 'agent-copy'
        shutil.copyfile(binary, executable)
        executable.chmod(0o700)
    child = subprocess.Popen(
        [executable, *command, '--no-tui'],
        env=dict(os.environ, DARCBENCH_HOME=str(home), NO_COLOR='1'),
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        deadline = time.monotonic() + 90
        header = b''
        while b'start  cpu.mixed' not in header:
            left = max(0, deadline - time.monotonic())
            assert select.select([child.stdout], [], [], left)[0], (case, 'start timeout')
            chunk = os.read(child.stdout.fileno(), 4096)
            assert chunk and len(header) < 65536, (case, 'missing start')
            header += chunk
        if case == 'terminate':
            # A regular CLI run has no local control listener.
            control('status','--live',expected=1)
            replacement = pathlib.Path(root) / 'replacement'
            replacement.write_bytes(b'new file')
            replacement.replace(executable)
            # A literal filename must never be confused with a kernel suffix.
            (pathlib.Path(root) / 'agent-copy (deleted)').write_bytes(b'unrelated file')
        if sig is None:
            child.stdout.close()
        else:
            child.send_signal(sig)
        _, err = child.communicate(timeout=90)
        assert child.returncode == (130 if sig else 1), (case, child.returncode)
        assert b'panicked' not in err
    finally:
        if child.poll() is None:
            child.terminate()
            child.wait(timeout=90)
    cancelled(case, home)
PY
then ok "Local control, signals, a closed pipe and a lost terminal preserve verifiable cancelled runs"
else bad "CLI cancellation, output failure or scratch cleanup"; fi

echo
printf 'passed %d, failed %d\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
