# Installation and discovery

This guide covers the local Linux candidate `0.3.0-rc.3`. It has no published
release or tag. The examples use a source checkout. The distribution plan and
publication checks are in [Release strategy](RELEASE-STRATEGY.md).

## Build and inspect

Use the pinned Rust toolchain from the repository root. For the React dashboard,
build the web assets first. The web project pins pnpm 11.20.0 and accepts Node
`^22.13.0 || ^24.0.0 || >=26.0.0`.

```bash
(cd apps/web && pnpm install --frozen-lockfile && pnpm build)
cargo build --release --locked -p darcbench-agent
./target/release/darcbench --version
./target/release/darcbench inspect
./target/release/darcbench doctor --profile quick
```

Without `apps/web/dist` the Rust build embeds a small fallback console.
`doctor --json` reports `ui_bundled`. Neither dashboard needs Node on the
machine running the agent. The optional `node.runtime` workload uses the
machine's installed interpreter.

For a static binary, run one of these commands on an x86-64 Linux build host.
The script can install the Rust target with rustup and download the pinned Zig
archive. It checks the archive hash and the static link. The output is
`target/<target>/release/darcbench`.

```bash
scripts/build-static.sh --target x86_64-unknown-linux-musl
scripts/build-static.sh --target aarch64-unknown-linux-musl
```

The remaining examples assume that the chosen executable is on `PATH`.
Run the agent as an ordinary user with a dedicated state directory. Bare
`darcbench` prints guidance. It starts neither a benchmark nor a listener.

## Read-only discovery and preflight

`inspect` collects local inventory and redacts identifying fields by default.
Use `inspect --include-sensitive` only for local review. Discovery checks
installation markers and system data including `/proc` and `/sys`. It does
not execute detected software to get version strings. Cloud detection uses
local DMI evidence and avoids cloud metadata endpoints.

Evidence includes detected panels, web servers, runtimes, databases, container
tools, security software and listening TCP ports. A file marker alone does
not establish that a service runs, that the user can access it or that a
workload can start. Missing information appears in `gaps` where detected.

| Production likelihood | Signals |
|---|---|
| `Likely` | A hosting panel or a TCP listener on port 80, 443, 3306, 5432, 6379, 11211 or 27017 |
| `Possible` | Installed web server, non-empty `/var/www` or incomplete TCP listener coverage without a stronger signal |
| `Unlikely` | No production signals and complete TCP listener tables |

Preview the exact selection with `doctor` before using `run`. Both accept
`--profile`, `--modules` and `--duration-minutes` subject to the same planning
rules. An explicit module list produces a custom run. The fixed
`standard-local` preset uses Standard sampling without external transfers.

Preflight reports resource estimates, warnings and blockers. A non-observational
workload on a likely production host or a one-minute load above twice the
effective logical CPU count raises `ProductionRisk`. With warnings at that
risk level, proceeding requires `run --force`. A blocker always stops the run.
Review [workload prerequisites](ARCHITECTURE.md#workload-prerequisites) before
selecting PHP, Node or container workloads. Runtime discovery, image checks
and execution can still fail after preflight.

The optional [strict CLI policy](OPERATIONS.md#strict-cli-checks) blocks
all TCP listeners including SSH, incomplete listener discovery, detected
database installations and production signals. Check other workloads and
tenants independently even when all probes pass.

## Dashboard access

```bash
darcbench serve
```

The default is HTTP on `127.0.0.1:7842`. For access from a workstation,
forward that port over SSH and open the printed loopback URL there.

```bash
ssh -N -L 7842:127.0.0.1:7842 user@server
```

`--bind` takes an IP address. Binding beyond loopback can expose the agent
and credentials to other machines. Plain HTTP offers no transport encryption.
Use a trusted tunnel or a dedicated HTTPS origin with a loopback upstream.
`--port` rejects zero, privileged ports, 3306, 5432, 6379 and 8443. The agent
checks for existing listeners and also requires the actual bind to succeed.

The generated bearer contains 256 random bits. Treat the complete startup URL,
including the `--json` output, as a secret. A fixed `DARCBENCH_TOKEN` or
`--token` must contain at least 32 printable ASCII bytes without surrounding
whitespace. A command-line value may appear in process listings and shell
history. With a fixed credential the startup URL contains no token. Add
the URL-encoded fragment privately before opening it in a trusted browser.
For a supervised service use [a private token file](OPERATIONS.md#as-a-systemd-service).

- The UI shell, assets, `/healthz` and `/api/v1/meta` are public.
- The dashboard reads `#token=…` from the URL fragment and exchanges it via
  `POST /api/v1/session` using `Authorization: Bearer …`. The fragment stays
  out of the HTTP request target. Keep the URL private even after first use.
- The distinct `darcbench_session_<id>` credential is shared by sessions of
  one serving process. The identifier differs between processes. Its cookie uses `HttpOnly`, `SameSite=Strict`, a maximum
  age of 86400 seconds and a path scoped to the dashboard. It is marked
  `Secure` when the forwarded client scheme is HTTPS. Restarting the agent
  invalidates the read credential.
- The cookie permits authenticated reads, including SSE. The legacy `?token=`
  query also grants read access but can expose the bearer in logs. Use the
  authorization header for API clients. Preflight, run creation and
  cancellation require the bearer header.
- `GET /api/v1/inventory?include_sensitive=true` reveals sensitive fields only
  with the bearer header **and** a loopback bind. A reverse proxy can still
  reach such a listener. Treat the proxy and its origin as trusted.

## Reverse proxy

[ADR-0014](adr/0014-reverse-proxy-integration.md) describes the opt-in design.
Use panel-managed integration on panel hosts. Discovery of a hosting panel
blocks preview, apply and verification. These operations require a recognised
server layout. The agent leaves virtual hosts, reloads and firewall policy
under operator control.

1. Keep `serve` on `127.0.0.1`. Preview the exact prefix and upstream port.

   ```bash
   darcbench proxy preview --server nginx --port 7842 --location /darcbench/
   ```

2. Inspect the proposed file and include directive. For staging and rollback,
   the configuration directory and proxy state root must belong to the
   caller and exclude group and other writes. Use the same account and state
   directory for subsequent proxy operations. The dashboard can run under a
   separate unprivileged account.

   ```bash
   darcbench proxy apply --server nginx --port 7842 --location /darcbench/ --confirm
   darcbench proxy status
   ```

3. Review the validation result. Apply attempts an isolated nginx syntax
   check. Apache fragment validation is unavailable. An unavailable validator
   can leave a staged snippet. A reported validation failure triggers rollback.
   Add the printed include inside the chosen server or virtual host, then
   check the complete configuration before reloading it yourself.

   ```bash
   darcbench proxy verify --server nginx
   ```

Use `--server apache` throughout for Apache. The target is
`/etc/nginx/darcbench-location.conf`, `/etc/apache2/darcbench-location.conf`
or `/etc/httpd/darcbench-location.conf`. The generated configuration redirects
the exact non-root mount to its trailing-slash URL, strips the prefix upstream
and replaces client-supplied `X-Forwarded-Proto` and `X-Forwarded-Prefix`.
Open the public HTTPS URL with the same private token fragment. Keep the
dashboard on an origin isolated from untrusted site content. Exclude
credentials from logs and preserve streaming responses.

Apply records `proxy.json` before displacing an existing file. It can move
the original to a sibling with suffix `.darcbench-backup`. Preserve both the
receipt and any backup. An incomplete reference search prevents the
replacement of an existing operator file.

`proxy status` compares the snippet and backup with the receipt. It
checks files on disk. Use `proxy verify` for the server's configuration
syntax and check routing after your own reload. For scripts, read
`darcbench --json proxy status` as follows.

| Observation | Meaning |
|---|---|
| Exit 0, `installed: false` | No receipt in this state directory. Files elsewhere remain outside this check. |
| Exit 0, `matches_receipt: true` | The generated bytes match. Any required backup matches its recorded digest. |
| Exit 2 | A receipt exists and the staged files need review. Keep the receipt and both files. |
| Other failures | No reliable conclusion. Read the error before continuing. |

For compatibility, `installed` means a receipt exists. With a receipt,
`file_present` checks for a file at the recorded path. Inspect
`snippet_status` and `backup_status` to distinguish a missing or
modified file, an unexpected backup and a legacy backup without a
digest. `original_restored` means the original is already at its
recorded path. This can occur either side of an interrupted move.
Status never restores, deletes or reloads anything.

To undo the integration, remove the include from the
virtual host first, inspect the proposed rollback and then confirm it.

```bash
darcbench proxy rollback
darcbench proxy rollback --confirm
darcbench proxy verify --server nginx
```

Reload only after the complete configuration passes. Rollback checks the
recorded destination, expected snippet and backup before restoration.
The search for remaining includes covers the configuration directory and what
it links to, and rollback refuses if any of it cannot be read. It cannot see
an include in a file kept elsewhere. Check the active configuration yourself. `--force` bypasses this search and a dangling
include can break the next reload. If recovery stops, inspect the files and
receipt before making any further changes.

## State and removal

Choose `--home` or `DARCBENCH_HOME` for an explicit location. The defaults
are `$XDG_STATE_HOME/darcbench`, `$HOME/.local/state/darcbench` and finally
`/var/lib/darcbench`. Use a dedicated absolute path protected from other
users' writes. The agent rejects symlinks, unexpected top-level entries,
unsafe ownership, overly broad paths and repository roots. New directories
use mode `0700`. A root-owned sticky directory may be an ancestor of a
private state directory. See [Data model](DATA-MODEL.md#on-disk-layout).

Stop processes using the state, roll back any proxy receipt and preserve
needed evidence before removal. Both commands check the managed state marker,
key, recognised database and run files where present.

```bash
darcbench uninstall
darcbench uninstall --confirm
```

The first command previews removal. Confirmation deletes recognised state,
including the signing key and eligible run directories, subject to ownership
and artifact checks. Unrecognised files, runs signed by a different key or
non-empty `scratch` or `external` directories can block removal. A state root
must have at least three normal path components for removal. The executable,
separate exports and any manually added server directives remain under
operator control.
