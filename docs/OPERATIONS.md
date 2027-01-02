# Operations

## Shell completion

Generate a script with the same verified binary you run. The command
writes to standard output. It never installs a file, creates agent state,
starts a measurement or asks a running agent for suggestions. Regenerate
the script when switching builds.

To enable completion for the current session, use the line for your shell.
Replace `darcbench` with `./darcbench` if the executable is in this directory
and outside your search path.

| Shell | Command |
|---|---|
| Bash | `source <(darcbench completions bash)` |
| Zsh with compinit loaded | `source <(darcbench completions zsh)` |
| Fish | `darcbench completions fish \| source` |
| Elvish | `eval (darcbench completions elvish \| slurp)` |
| PowerShell | `darcbench completions powershell \| Out-String \| Invoke-Expression` |

Try Tab after `darcbench report --sam` or `darcbench proxy pre`. Bash,
Fish and Zsh also suggest profiles and individual module IDs for
`doctor` and `run`. You can still type comma-separated module lists.
Static scripts do not read stored run IDs or access tokens.

For tools that manage their own installation, use
`darcbench completions bash --json`. Its `shell` field identifies the
target and `script` holds the exact script text, including the final newline.

## Running the agent

```bash
darcbench serve                          # loopback, generated token
darcbench serve --port 9000              # alternative port
darcbench serve --json                   # machine-readable startup info
```

The agent checks for existing listeners and binds the requested address
before creating state or rebuilding the history index. A port conflict
leaves the existing service and agent state untouched. Choose a different
port with `--port`. Wait for the startup line before opening the dashboard.
The socket can be bound while the agent is still checking old results.

By default the startup URL contains a bearer valid for the lifetime of
the process. Protect that URL and any captured startup output. When a
fixed token is configured, the agent prints the base URL and omits the
secret. In a trusted browser append `#token=` followed by the URL-encoded
value. The bearer remains valid after the read-only cookie exchange.
Starting the server never starts a benchmark.

### Process and thread limits

`run` and `serve` check that Linux can start a scheduler, the blocking
workload task and the watchdog together. They use a second scheduler
when there is capacity and more than one CPU. The agent sets that count
directly, independently of `TOKIO_WORKER_THREADS`. The workload still
chooses its own parallelism from the machine's CPU allocation.

If startup reports a worker shortage, check the account's process limit,
the service's task limit and available memory. `doctor` and saved-result
commands can still run without the scheduler pool. The startup check
cannot reserve resources for later use. Starting an interpreter, sending
its input and reading both output streams can still fail during a run.
See the [process-limit trials](experiments/2026-12-30-worker-limits.md).

### Remote access

**Use an SSH tunnel** to reach the default loopback address.

```bash
ssh -N -L 7842:127.0.0.1:7842 user@server
```

The loopback listener can reveal identifying inventory to a bearer
holder through the tunnel. The agent speaks plain HTTP. Keep it private.
For a reverse proxy use a trusted HTTPS origin, restrict access and
avoid logging credentials.

### As a systemd service

Use a dedicated unprivileged user. Its home must differ from the
managed state directory. Give it a private file at
`/etc/darcbench/dashboard.token` outside that state. Use a trusted
parent directory and a single regular file owned by the service user,
mode `0400`, with one link. Supply 32 random bytes encoded as 64 hex
characters on one line. A final LF or CRLF is optional. Keep all
credentials out of the unit text and command line.

```ini
[Unit]
Description=DARCBench agent
After=network.target

[Service]
Type=simple
User=darcbench
Group=darcbench
Environment=DARCBENCH_HOME=/var/lib/darcbench
StateDirectory=darcbench
StateDirectoryMode=0700
ExecStart=/usr/local/bin/darcbench serve --port 7842 --token-file /etc/darcbench/dashboard.token
StandardOutput=null
Restart=on-failure

# The agent needs none of this. Deny it.
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/lib/darcbench
ProtectKernelTunables=true
ProtectControlGroups=true
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
LockPersonality=true
MemoryDenyWriteExecute=true

[Install]
WantedBy=multi-user.target
```

The service reads the file at startup. To rotate the token, replace
the file privately and restart the service. Supply only one of
`--token-file`, `--token` or `DARCBENCH_TOKEN`. A file token can contain
32 to 4,096 printable ASCII bytes without surrounding whitespace.
The agent refuses symlinks at the final component, multiple links and
group or other permissions. A systemd credential made accessible by
[an ACL](https://github.com/systemd/systemd/blob/v255/src/core/exec-credential.c#L176-L194)
can fail these checks. This example uses a dedicated file directly.
See the [systemd environment guidance](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#Environment=).

The sandbox can limit JIT compilation, temporary storage and the
visibility of the host. Run preflight in the same service context.
Check the effective CPU, memory and scratch configuration before
interpreting the results.

## Before running on production

1. Run `darcbench doctor` with the profile, duration and modules you plan to
   use. Read every finding. A production warning warrants a maintenance
   window or an isolated development server.
2. Check thermal headroom, effective CPU and memory limits, scratch space,
   retained evidence, expected duration, logical writes and external traffic.
   Even a CPU-only run writes artifacts. Multi-worker tests can occupy the
   entire CPU allowance.
3. Check other tenants and services independently. A quiet listener table
   cannot establish that a host is idle. Use a dedicated machine for
   calibration and for tests where a failure would disrupt users.
4. Keep cancellation available through the dashboard, an interrupt in
   the CLI or an authenticated `POST /api/v1/runs/{id}/cancel`. Retain
   interrupted results when investigating a failure.

### Strict CLI checks

Use the same flags in both commands on a dedicated idle machine with a
local console. Keep SSH and the dashboard off this machine during the run.

```bash
darcbench doctor --require-all --profile quick &&
  darcbench run --require-all --profile quick
```

The opt-in policy refuses any visible TCP listener, including loopback,
incomplete listener coverage, detected database installations or production
signals. On admissible hosts it probes selected PHP and Node interpreters,
the local container engine and the required pinned images. Preload images
beforehand. These checks start no containers and cannot predict every
runtime failure. The run checks readiness again. Even `--force` cannot
override a blocker.

For `network.transfer`, the agent also checks that it can configure TLS
using the local trust store and confirm at least one administratively
enabled non-loopback interface through Linux sysfs. Virtual and IPv6-only
interfaces qualify. The preview sends no DNS requests or measurement
traffic. It cannot establish carrier state, routing, DNS service, remote
availability or whether the local roots will validate a specific endpoint.
A missing prerequisite gives a `network.readiness` warning in ordinary
mode. With `--require-all` it blocks the whole plan before measurements.

A preflight refusal prevents measurement. After a completed run a failed,
degraded, skipped or missing selected module or missing metric yields exit
1 and leaves the signed evidence for review. In automation require exit 0
and verify the evidence and verdict independently. Quick and explicit
subsets can finish all selected work and remain Partial or Custom. Without
`--require-all` a completed run can exit 0 with failed modules.

### Check a saved run for completion

To check results after an ordinary run on a dedicated test host, including
a session over SSH, keep the bundle with its original event log. From the
recording directory run

```sh
darcbench verify bundle.json --events events.ndjson --require-complete --json
```

The command reads the two files without launching measurements. It applies
the same completion rules used after a strict run. It also requires a
reproduced score card and checked workload contracts. On success it exits
0, including for an otherwise complete Quick or Custom recording. Exit 4
identifies a verified recording that missed a requirement. The
[JSON response](DATA-MODEL.md#reports-and-verification) explains the first
failure. A broken event log still gives exit 3.

This check covers the plan recorded in the bundle. Compare that plan and
producer with your intended campaign separately. A successful check
establishes neither host isolation nor comparability. Keep all preflight
protections in place and check the original `run` exit status as well.

### Control from a second terminal

Opt in when starting a foreground CLI run. In a second shell on the
same Linux host, use the same account, agent version and state directory
(`--home` or `DARCBENCH_HOME`). Both processes need to see each other's
user namespace in `/proc` and share a network namespace.

```sh
# First terminal, on a dedicated test machine
darcbench run --local-control --profile endurance --duration-minutes 60 --modules cpu.mixed

# Second terminal
darcbench status --live
darcbench status --live --json

# Only to stop early, replace RUN_ID with the full run_… value above
darcbench cancel RUN_ID
```

The listener is local to this run. It opens no TCP port. Anyone sharing
the account can ask for a stop. Check occasionally because frequent polling
can affect measurements. Plain `status` still reads history. For a dashboard
run, use its authenticated controls.

An acknowledgement means the agent received the request. Allow the current
workload to stop and cleanup to finish. If a reply times out, check again
before retrying. A run already finalising can finish normally. For a signed
cancellation, the original `run` process exits 130 and
`darcbench report RUN_ID --summary` reports an invalid verdict and exits 3.
The listener disappears when the run ends. It does not keep SSH alive.

For a completed run, `darcbench report RUN_ID --score --json` reads both
saved files and reproduces the arithmetic. Require exit 0 before reading
stdout. Check `local_verdict`, `breakdown.total_is_standard` and
`breakdown.uncalibrated` separately. A successful read can have
`breakdown.total` set to null. Use `--cycle` only with `--samples`.
The scoring model selects its own cycle.

For a private handout, write to a new file in a directory you control.

```sh
(umask 077 && set -C && darcbench report "$RUN_ID" --sheet > score.html)
```

Open the file only after exit 0. Set `RUN_ID` to the saved recording ID
or omit the argument to use the usual latest-run selection. The
[printing guide](READING-A-REPORT.md#print-a-score-sheet) covers the
dashboard and browser settings.

### Runs that end early

When preflight refuses a plan, the signed diagnosis lists the blocking
checks or identifies production risk warnings. Use `doctor` with the same
plan and agent home to see the findings. Free space is checked separately
for agent state, results and scratch. Use the additional MiB shown for the
affected filesystem. It is rounded up from the byte deficit, so subtracting
the displayed values can give a different answer. If the free space could
not be read, restore access to the mount before retrying.

If you see `storage.results_inodes`, check `df -i` on the filesystem that
holds `runs/`. Even with ample free bytes, a full inode pool prevents new
files. Publishing needs at least four free inodes, plus one for each
missing parent directory. The index, scratch files and other writers
may need additional space. A filesystem reporting no fixed inode pool
still has to pass the free byte and memory checks.

The agent checks space again between Endurance cycles and before saving the
actual files. A late failure to save leaves a failed, invalid run. The CLI
withholds the scores and prints the reason. A memory-backed results mount
must fit the live memory budget as well as the filesystem limit.

For a second copy, capture `run --json` in a new private file on a volume
with room. Preserve stdout even on exit 1. Once a signed bundle exists,
an error writing a separate `--output` file still leaves the primary JSON
on stdout. An invalid destination detected before startup produces no run.
Check `verify`, the verdict and any event log before using a recording.
A saved copy of the bundle alone cannot replace the event log.

An interrupt, a termination signal and a dropped SSH session all cancel the
run and still sign what was measured, with an invalid verdict. Use `nohup` or
a terminal multiplexer to keep a long run going after disconnecting. The agent
leaves a hangup that `nohup` ignores alone.

A crash, a kill or a power loss leaves no result. `darcbench status` and the
start of `darcbench serve` name such runs, how far they got and the paths left
behind. `status --json` lists them under `interrupted`, or gives null while
another process is running a benchmark and nothing can be concluded. The agent
never deletes the leftovers. Inspect and remove them yourself.

Before provisioning, each container module persists its random resource
label in the run's scratch directory. For interrupted work see
`interrupted[].container_labels`. A marker can precede the first launch.
Confirm the run has stopped, check the matching engine, inspect exact
labels on containers, networks and images and check for other users before
removing resources. Never prune all resources sharing a label key. For a
completed run with a cleanup error, use the label in the module result.

## Interpreting results

| Observation | Checks to make |
|---|---|
| High coefficient of variation | Inspect every sample, the median absolute deviation, sample count, order, timing and concurrent work. |
| Sustained steal time | Check hypervisor scheduling, CPU counter scope and coverage. Look for separate provider evidence before attributing a cause. |
| Weak scaling across workers | Review physical cores, SMT siblings, scheduling quotas, affinity, memory bandwidth and workload size. |
| Falling clocks | Check sensor availability, thermal headroom, power limits, frequency policy and the active set of cores. |
| Partial verdict | Read the independent reasons, coverage and calibration status. |
| Invalid verdict | Check cancellation, missing evidence, contract violations, signatures and arithmetic independently. |

## Artifacts

Open large recordings between measurements. `report` and `compare` take
a shared lock while reading bundles in a managed directory. The terminal
summary and timeline also hold it through event verification. The dashboard coordinates
[saved results](API.md#reading-history-during-a-measurement) with the same
lock. A busy state requires a new request. No command queues a workload.

For [copied recordings](READING-A-REPORT.md#compare-copied-recordings),
`compare --recordings` reads the two named directories directly. Like
`verify`, it does not acquire a lock on an agent's state. Use private,
unchanging copies outside live history. Both files in each directory must
be regular files. A symbolic link in place of either file or the selected
directory is refused. No import, index rebuild or local key is needed.

While a run or cleanup holds the state, `status` skips the archive scan.
It can show cached rows, including stale ones. An empty cache says nothing
about which files exist. Check `state_busy` and `history_checked` in
`status --json` and repeat the command when idle. The dashboard startup
also needs an idle state to reconcile the index. An already running
dashboard can stay open. Replacing a bundle while the dashboard is open
hides its old summary. After restoring an original file run `darcbench status`
when idle, then reload the history. If it stays hidden, check the directory
ID and run `darcbench verify` on the file. A signature failure leaves the
original file untouched and blocks confirmed pruning. A valid signature
alone does not establish the identity of the signer or the accuracy of the
measurements.

If the index reports unreadable run IDs, stop the agent and any dashboard
using that state directory. Keep the complete state directory backed up.
With all writers and readers stopped, move the managed `index.db` and any
of its `-wal`, `-shm` or `-journal` companions together into a separate,
private backup directory. Leave the signing key, state marker and runs in
place. Run `darcbench status --json` with the original home, wait for
`history_checked` to be true and check the expected runs before any cleanup.
The first scan opens and authenticates every bundle. Allow extra time for
large histories.

The history lock protects one state directory. A separate copy, a
standalone `verify` on file paths or a different application can still
compete for CPU, memory and I/O. Run those checks on another host or
wait until measurements finish.

```text
$DARCBENCH_HOME/runs/<run_id>/
  bundle.json     signed measurements, context, scores and digests
  events.ndjson   stream including per-tick observations and terminal events
  report.html     self-contained presentation for the recorded build
```

Back up the complete run directory privately. The signed summary cannot
reconstruct the event stream. For a restored run, point `run` at its directory
and check the actual files together.

```sh
darcbench verify "$run/bundle.json" --events "$run/events.ndjson" --json
```

A valid signature covers the recorded digest of the event prefix. Terminal
notifications require separate consistency checks. Keep the original report
when its exact rendering matters. Follow the
[privacy guidance](PRIVACY.md) before sharing any artifacts.

Protect `agent.key`, the installation's private Ed25519 seed, separately with
mode 0600. Its loss can break access to existing state and private enrolment.
Old signatures remain verifiable with the embedded public keys. Avoid cloning
a signing identity across machines.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `port 7842 already has a listener` | Something else is bound | `--port 9000`. The agent will not displace a service |
| `401 unauthenticated` | Token missing or wrong | Open the private dashboard URL with the correct `#token=` fragment |
| `403 csrf_protection` | Mutation attempted with cookie/query auth | Send `Authorization: Bearer` |
| `409 run_in_progress` | Another run active | Wait or cancel it; concurrent runs measure each other |
| `409 state_busy` | A run, history check or cleanup needs the same state | Wait until it finishes. Reopen the recording or check the plan before starting a new run. |
| `409 run_finished` | Cancelling a run that has already ended | Nothing to do. Read its result |
| `410 replay_unavailable` | SSE position evicted from the buffer | Refetch the run, then resubscribe |
| Dashboard shows the built-in console | UI not compiled in | `(cd apps/web && pnpm build) && cargo build --release` |
| Preflight blocks on free space | Missing capacity or an unreadable filesystem | Check state, results and scratch mounts separately. Preserve the 2 GiB reserve and the storage fixture's one-eighth limit. |
| `verify` exits 1 | Read or parse error, including a lossy JSON conversion | Check paths, schema compatibility and original bytes. |
| `verify` exits 3 | Signature failure, invalid independent verdict or inconsistent event log | Inspect each JSON field. A correctly signed cancellation can also return 3. |
| `verify --require-complete` exits 4 | Recording verified, completion check failed | Review `completion.failure` and the original module statuses. |

Logs go to **stderr** (`--log debug`), so `--json` output on stdout stays a
clean parseable document.

## Security notes for operators

- Fragments stay out of HTTP request targets. Legacy query tokens can
  appear in access logs. Header logging can expose both kinds of credentials.
- Keep access private. Use a trusted tunnel or authenticated HTTPS proxy.
- Use an unprivileged account. Access to a container engine can grant
  substantial control over the machine. Review its privileges separately.
- `darcbench uninstall` previews removal. Confirmation can remove the
  signing seed and invalid results as well as completed runs. Roll back
  installed proxy integration first. Check separately managed service
  units, secrets, exported files, images and remote history. See
  [state and removal](INSTALLER-AND-DISCOVERY.md#state-and-removal).

## Upgrading

Back up the state before upgrading. Verify the release and stop running
agents before replacing the binary. The index may be rebuilt from bundles.
An older binary can refuse a newer schema. Keep the versioned original
artifacts, then verify representative runs with the new build. A separate
rescore preserves the original measurements and scores.
