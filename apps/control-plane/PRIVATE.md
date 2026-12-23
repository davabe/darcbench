# Private history on a single Linux host

This preview is for trusted local operators with a dedicated PostgreSQL
database and a private directory on one machine. HTTP runs over a Unix
socket. The service has no TCP listener. Do not expose it via a public proxy.
The [API contract](openapi.yaml) describes 15 paths. This preview keeps
history and rescoring private. The local `0.3.0-rc.2` preparation adds no
public upload route, leaderboard or verification tier.

## Try it without a production database

From the repository root, run the following as a regular user with PostgreSQL
server binaries available via `pg_config`, Python 3 and the pinned Rust toolchain.

```bash
./scripts/check-private.sh
```

The test creates a disposable PostgreSQL cluster with TCP disabled, tests two
organisations and three teams, and stops and removes the cluster. It uses
temporary identities and re-signed test copies of an archived bundle. These
are fixtures. No benchmark runs, database imports or real uploads are needed.

## Set up a private instance

Use an empty, dedicated UTF-8 database owned by an unprivileged role. Local
peer authentication is sufficient when the OS account maps to that role.
Each connection checks UTF-8 encoding and refuses superuser and BYPASSRLS
roles. Supply the absolute directory containing PostgreSQL's port 5432
socket. Use a trusted local PostgreSQL instance. Keep each database paired
with its own object directory and those paths separate from agent state.

Run the agent's `connect` commands and the service under the same OS account.
Before sending a bearer token, the agent checks the UID of the connected
Unix peer against its effective UID. Other processes under that UID remain
trusted. This check covers the agent client. Tools such as curl still rely
on the operator choosing the correct protected socket.

Use owned, absolute private paths for the API socket parent, object directory
and recovery output parent. The service rejects symlink components,
parent traversal and parents writable by another account, except for
root-owned sticky ancestors such as `/tmp`. Mode `0700` works for all three.
The worker needs search permission on the object directory. Binding requires
write and search permissions. Publishing and credential recovery also need
directory read permission for syncing.

```bash
umask 077
export DARC_PG_SOCKET=/var/run/postgresql
export DARC_PG_DATABASE=darc
export DARC_PG_USER=darc
cargo build --locked --release -p darcbench-agent -p darcbench-rescore
export PATH="$PWD/target/release:$PATH"
export DARC_STATE="$HOME/.local/state/darc-history"
install -d -m 700 "$DARC_STATE" "$DARC_STATE/objects"
export SOCK="$DARC_STATE/api.sock"
darcbench-control init
darcbench-control provision --org Example --team Lab --owner lead > "$DARC_STATE/owner.json"
darcbench-control serve --socket "$SOCK" --objects "$DARC_STATE/objects"
```

`init` creates [schema 1](migrations/001.sql) once in a transaction. Other
commands check the schema version on connection. Provision another team
with the same organisation label to reuse the organisation. A duplicate
team fails. The account that can issue these database commands is a trusted
administrator. Keep the returned owner credential private.
`provision` writes its only copy as JSON to standard
output. Redirect it to an unused path with a private umask. Avoid terminal
capture, shell tracing, existing files and automatic log collection.

In a second shell with the same environment run the queue consumer. Omitting
`--watch` drains available work and exits. Each transaction claims one job
with `FOR UPDATE SKIP LOCKED`. Interrupting it before commit leaves the job
pending. With `--watch`, a database error is logged and the round is retried
on a fresh connection. A job for a scoring model this build does not know
stays queued for a worker that does. A unique key binds each result to a team, canonical digest and model.

```bash
darcbench-control work --objects "$DARC_STATE/objects" --watch
```

The service handles SIGINT and SIGTERM and checks the socket's type,
owner, device and inode before unlinking it. A crash can leave the path
occupied. Check for an active process and verify the file before manually
removing a stale socket. A new service instance refuses to replace it.

Check the object path before starting the worker. The directory has no
database identifier. Selecting a different, valid directory can quarantine
queued jobs as missing objects. The recovery procedure below also applies
after correcting that path.

## Recover a lost team owner key

The trusted local database operator can replace the credential of an
existing active owner. This requires database access, separate from any
API key. There is no HTTP recovery endpoint. First verify the identity and
team out of band. Then preview the exact organisation, team and owner.

```bash
darcbench-control recover-owner --org Example --team Lab --owner lead
```

Check the returned IDs against the provisioning record. Supply the preview's
`confirm` value and an unused absolute path in a private directory.

```bash
darcbench-control recover-owner --org Example --team Lab --owner lead \
    --confirm "$CODE_FROM_PREVIEW" --output "$DARC_STATE/recovered.json"
```

The code guards against stale or concurrent confirmations. It grants no
access by itself. The command writes a fresh mode 0600 credential file
before committing, then reports the owner ID and invitation count. The old
key and outstanding invitations issued directly by that owner stop working.
Other members, enrolled agents and evidence remain intact. The audit log
records `owner.recovered` with a null actor for the local administrator.

If writing fails, the old credential remains valid. After an interrupted
commit, check the new credential against `GET /v1/me` before assuming the
change took effect. Keep the file private and update the operator's
credential reference after verification. Review grants separately if the
old key might have been exposed.

## Enrol one agent and submit one file

These examples require curl and jq. Use an installation that owns the selected
bundle. Never copy the private signing seed to the service. The initial
identity command prints the public half and creates a signing key only when
one is absent. Run the example from a private shell with tracing disabled.

```bash
umask 077
owner_request() {
    jq -r '"Authorization: Bearer " + .token' "$DARC_STATE/owner.json" |
        curl --disable --fail-with-body --silent --show-error --unix-socket "$SOCK" --header @- "$@"
}
identity="$(darcbench connect identity)"
invite="$(jq -c '{name:"lab-01",public_key}' <<<"$identity")"
owner_request --json "$invite" http://localhost/v1/invites |
    jq -er .token |
    darcbench connect enrol --socket "$SOCK" > "$DARC_STATE/agent.json"
jq -er .token "$DARC_STATE/agent.json" |
    darcbench connect upload --socket "$SOCK" /absolute/path/to/bundle.json
# Upload completion queues processing. Check job status before treating
# a snapshot as complete. Repeat the read after the worker has finished.
owner_request http://localhost/v1/runs
owner_request http://localhost/v1/history.html > "$DARC_STATE/history.html"
```

The invitation expires after 15 minutes and works once. The proof signs
the domain-separated ticket digest with the registered Ed25519 key. The
agent checks that no fields are lost during parsing, verifies its signature
and serialises the bundle with redaction enabled. A historical signature
covering private mount details can still be
verified locally. The agent refuses to upload that bundle, since changing
the signed fields would invalidate it. Cancellation can still address an
old transfer by its hash. Review free-form warnings and context before
uploading. Redaction cannot identify sensitive prose. Each upload requires
an explicit action for one file.

### Storage and interrupted transfers

Each team gets a separate 1 GiB logical limit by default. Configure the same
limit on all instances sharing a database with `serve --team-quota-mib N`
(1 to 1048576 MiB). The first accepted chunk reserves the full declared size.
A new upload that cannot fit returns HTTP 507. An existing reservation
survives restarts and a lower limit. Only new reservations are blocked.
Completion moves the same bytes into committed use, including evidence
later rejected by a scoring job. Additional scoring models cost no extra
evidence bytes. This accounting excludes database overhead, orphan files,
backups and temporary copies. Monitor physical disk space separately.

Human members can check capacity. The uploading agent can cancel an
unfinished transfer with the original signed file. Cancellation is idempotent
and leaves completed runs untouched. Inactive reservations expire after
24 hours, even if the worker has not swept the staged data yet.

```bash
owner_request http://localhost/v1/storage
jq -er .token "$DARC_STATE/agent.json" |
    darcbench connect cancel --socket "$SOCK" /absolute/path/to/bundle.json
```

Repeat the upload command after interruption. The transfer id hashes the
exact compact JSON bytes, while the run digest hashes the canonical bundle.
The service checks the SHA-256 transfer ID, the exact compact redacted
encoding, the enrolled key and signature, and the current `darcbench.events/1`
and `darcbench.bundle/1` identifiers. It computes the canonical digest.
Every PUT needs exactly one unsigned decimal `Upload-Offset` and
`Upload-Length`. A stale offset or a changed reservation length conflicts.
A retry of the final range can return the existing completion record.
Completion means queued. A failed score check leaves a rejected job
without a derived score. A missing or altered object produces
`object_unavailable`. Restore the original file
from backup and POST the same model to the run's rescore path. The retry
cannot replace a completed score card.

## Access and data boundaries

| Grant | Capabilities |
|---|---|
| Owner | Operator rights plus adding and revoking human members |
| Operator | Reader rights plus invitations, agent revocation, audit and rescoring |
| Reader | Own identity, history, run details, offline HTML and comparisons |
| Invitation | Redeem for the specified public key only |
| Agent | Resume, submit and cancel its own transfers |

Humans and agents can rotate their own token via `POST /v1/rotate`. The old
token stops working at commit. Store the response privately. There is no
self-service owner recovery in this preview. The database holds token hashes.
Revoking an operator also revokes outstanding invitations they issued.
Previously enrolled agents have independent credentials and can be revoked
separately. The audit log records committed changes without bearer tokens.
Reads and rejected attempts are outside the log.

Each credential selects exactly one team. The service checks roles and team
ids in queries. PostgreSQL additionally forces row-level policies on uploads,
runs, jobs and audit records. This isolates requests handled by the application.
The database owner and host administrator remain trusted. API keys identify
local accounts, with no email sign-in, multi-team user sessions or public pages.

Use a single `Authorization: Bearer` header. This API has no cookie login
or query credentials. Use `name` and `role` for members, or `name` and
`public_key` for invitations. Omit the other field entirely, including
when its value would be null.

Private defaults are 8 concurrent handlers, a 30-second request timeout,
120 requests per minute per credential, four incomplete uploads per agent,
256 KiB chunks and 8 MiB per upload. Requests outside the upload route
have a 4 KiB body limit. The upload validator permits at most 2,048 modules,
128 metrics per module and 256 samples per metric. A worker sweeps inactive uploads after
24 hours. The agent's local input limit is 16 MiB before compact encoding.
The offline batch reader has a separate 32 MiB limit. History pages
return at most 50 current-model jobs ordered by receipt. Pass the last
`seq` as `Before-Seq` to page backwards. The HTML export contains up to 50
records. The database query projects the two cards, category scores, metric
counts, state, time, identifiers and failure codes used by the view.
It includes contract coverage, missing or changing comparison facts,
reported CPU allocation and other relevant inventory gaps, incomplete and unattempted slots,
storage attempts without a verified device, distinct QD1 p99 keys
below the operation floor or the timer resolution, cache and
Web latencies, network paths, and measured Web capacity windows without
a dispatched request. Each field reflects the verification performed
when the job ran. An em dash or unavailable check in an older record
means the count is unknown. A zero is an observed count. Exporting the
history never rewrites earlier jobs. Missing comparison records count
attempts across all cycles. Changed settings count distinct modules.
The CPU count covers explicit failures to read worker count, quota or
affinity once per field. Other inventory gaps include shared system facts
and the disk or interface inventory for measured storage or network
modules. A zero cannot establish which controls an older agent inspected
or whether they stayed constant.

Keep exports private. Comparisons show two processed runs under the current
model. Matching agent or profile flags do not establish comparability.
The API returns `rankable: false`.

The service publishes mode `0400` files with an exclusive rename and syncs the
directory before the database commit. A filesystem without exclusive rename
gets a hard link instead, followed by removal of the staging name. An upload
that has arrived in full is finished even if its client disconnects. Other
requests are undone, so a lost connection never retires a key whose
replacement did not arrive. A failed commit can still leave an orphan. Reuse
requires identical bytes. Both reuse and worker reads require an owned regular
file with one link, mode `0400` or `0600`, the expected size and at most
8 MiB. Check those properties on restored backups.
The worker rechecks the transfer hash, run ID and canonical digest before
validation and rescoring. Back up both the database and the object root.
The preview has no object deletion, automatic retention policy for completed
runs, remote TLS transport, S3 backend or remote run execution.
Restrict access to trusted users and monitor disk use.
