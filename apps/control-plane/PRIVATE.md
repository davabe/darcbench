# Private history on a single Linux host

This preview is for trusted local operators with a dedicated PostgreSQL
database and a private directory on one machine. HTTP runs over a Unix
socket. The service has no TCP listener. Do not expose it via a public proxy.
The [API contract](openapi.yaml) describes 16 paths. This preview keeps
history and rescoring private. The local `0.3.0-rc.3` preparation adds no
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

`init` creates the [base schema](migrations/001.sql) then applies the
[versioned jobs migration](migrations/002.sql). Each step has its own
transaction. Use `migrate` to finish an interrupted upgrade from schema 1.
Service commands require schema 2 on connection. Provision another team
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
stays queued for a worker that supports it. A worker claims only jobs with its
own validator version. A unique key binds each result to a team, canonical
digest, scoring model and validator version.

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

## Upgrade and revalidate private history

For an existing database, stop **all old API and worker processes** before
changing schema. A worker with a live database connection may have already
checked its schema. Back up the database and the matching private objects
together. Complete any pending deletions first. Verify the backup and run
the following command as the service database owner.

```bash
darcbench-control migrate
```

The migration keeps forced team isolation active. It preserves completed
cards and their recorded validator versions. Older failures and results
without a recorded version receive `legacy-unknown`. Existing unfinished
schema 1 jobs adopt the installed validator. A retry on schema 2 is a no-op.
If migration fails, keep the services stopped and check the database error
before retrying. For rollback, restore the paired backup with its matching
binaries.

### Rehearse a paired restore

Use a dedicated backup administrator able to read all teams under forced
row-level security. Keep that privilege away from the service account.
With API and workers stopped, capture a full PostgreSQL dump and a copy
of the same private object directory. Protect both copies and retain the
matching application version, database role definitions and quota settings.
Restore to a separate empty database and directory with private permissions.
Check file bytes, ownership and modes, then run the matching service
against the restored pair on an isolated socket. Verify team access, audit
history, run details and storage usage. Process a new scoring job on the
copy to exercise the object reader. Secure or dispose of the rehearsal
environment because restored credentials and evidence remain sensitive.

The [private integration test](../../scripts/check-private.sh) rehearses
this with `pg_dump` and `pg_restore` in a temporary, socket-only cluster.
It restores into a second database in that cluster, reusing the test
roles. A separate drill is needed for loss of the entire cluster or host.

### Queue the current model and validator

After a successful upgrade, start the new API and worker. For any model
or validator change, check `GET /v1/runs` and the HTML snapshot. A run with
no job for the current pair has status `needs_validation`. Its earlier jobs
remain in `GET /v1/runs/{run}`. An owner or operator can use the
`owner_request` function below with the appropriate credential.

```bash
owner_request --request POST http://localhost/v1/revalidate
```

That request queues up to 100 missing pairs for the selected team. Repeat
until `created` is zero, then wait for processing. Neither completed nor
rejected jobs are overwritten. Use `POST /v1/runs/{run}/rescore` with
`{"model":"dbs/0.2.0-dev"}` to request another supported model under
the installed validator. A queued job explicitly targeting a different
validator still requires a compatible worker. Drain queues before changing
versions.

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
covering private mount details or a recognised
[historical container diagnostic](../../docs/PRIVACY.md#container-diagnostics)
can still be verified locally. The agent refuses to upload that bundle,
since changing the signed fields would invalidate it. The service also
rejects known diagnostic templates at final admission. Update the client
first to keep those bytes off the server. Cancellation can still address an
old transfer by its hash. Review free-form warnings and context before
uploading. Redaction cannot identify sensitive prose. Each upload requires
an explicit action for one file.

The service receives only the compact signed bundle. New job results carry
`verification_scope: "bundle_only"`. Keep `bundle.json` and `events.ndjson`
together in a separate private archive before pruning local state.
[Verify the pair](../../docs/OPERATIONS.md#artifacts) after a restore.
The service cannot reconstruct the event log from its database or objects.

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

### Delete a final run

Decide which final runs to retain, who can approve removal and which backups
and exports must be kept separately. There is no automatic expiry for final
runs. Review the run ID, receipt time, agent and `seq` in `GET /v1/runs`
and check all model and validator jobs in `GET /v1/runs/{run}`.

Only the team owner may request permanent deletion of one final run.
Supply the reviewed ID as `RUN_ID` and the exact sequence as `SEQ`.
The following command removes the signed object, all derived jobs and
the run record. Keep an independent archive when evidence must survive.

```bash
owner_request --request DELETE --header "Confirm-Seq: ${SEQ:?}" \
    "http://localhost/v1/runs/${RUN_ID:?}"
```

A missing confirmation is rejected. HTTP 409 can mean a stale sequence,
unfinished job, or missing or mismatched object. Restore the correct
private object before the first deletion attempt if necessary. Rejected
jobs are final. A later upload of identical bytes gets a different
sequence and requires fresh approval.

A committed `run.delete_requested` audit entry makes the intent durable.
The run now shows as `deleting` and cannot be read, compared or rescored.
Quota remains charged until the private file is unlinked, its directory
is synced and the final transaction records `run.deleted`. The audit log
retains the actor, run ID and sequence. This operation does not remove
copies in backups, exports or agent state.

If the response is lost, review the listing and audit log. Resume a run
in `deleting` state by repeating the same DELETE with the same sequence.
Use the original directory on the same device and inode. This also handles
an interruption between unlink and commit. A changed directory identity
blocks resumption. Restore the original mount or recover from the paired
pre-deletion backup before attempting further changes.

## Access and data boundaries

| Grant | Capabilities |
|---|---|
| Owner | Operator rights plus adding and revoking human members and deleting final runs |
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
Reads and rejected API attempts are outside the log. Page through `GET /v1/audit`
(100 records) or `GET /v1/principals` (200 records) by passing the last
`id` in a `Before-Id` header. Pages are ordered by descending ID.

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
return at most 50 runs ordered by receipt, including runs waiting for a current job. Pass the last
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
that has arrived in full is finished even if its client disconnects. Most other changes roll back on a disconnect before commit. A connection
lost after a rotation commits can leave the caller without the replacement
key. Recover the owner or have an authorised operator issue a new credential.
Check the audit trail before retrying an interrupted deletion. A failed commit can still leave an orphan. Reuse
requires identical bytes. Both reuse and worker reads require an owned regular
file with one link, mode `0400` or `0600`, the expected size and at most
8 MiB. Check those properties on restored backups.
The worker rechecks the transfer hash, run ID and canonical digest before
validation and rescoring. Back up both the database and the object root.
The preview has no scheduled retention for completed runs, remote TLS
transport, S3 backend or remote run execution.
Restrict access to trusted users and monitor disk use.
