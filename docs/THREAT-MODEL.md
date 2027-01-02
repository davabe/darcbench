# DARCBench threat model

This analysis uses STRIDE and the trust boundaries in
[the architecture](ARCHITECTURE.md). It describes the implementation prepared
for the local `0.3.0-rc.3` candidate. References to code and tests explain
how to inspect a control. They imply no external audit, approval, deployment
or execution of a release workflow.

## 1. Assets

| Asset | Impact of compromise |
|---|---|
| Host availability, production applications and stored data | Service disruption, data loss and storage wear |
| Existing web server, panel and firewall configuration | Unexpected exposure or a failed reload |
| Agent signing seed, dashboard credentials and external tickets | Forged claims, disclosure or unauthorised load |
| Private team grants, staged bytes, objects, job results and audit records | Cross-team access, lost evidence or incorrect history |
| Inventory, measurements and reports | Identification of a host or disclosure of operational information |
| Build inputs and distributed executables | Execution of modified code and loss of provenance |
| Other machines and network endpoints | Unintended requests or load |

## 2. Adversaries

| Actor | Capability and trust boundary |
|---|---|
| Network client or unrelated website | Can address exposed listeners or trigger requests from a browser |
| Other local account | Can manipulate its own files and connect to reachable local ports |
| Operator or process running under the same UID | Can read that account's credentials and alter its data. Host administrators and the selected local container runtime remain trusted |
| Submitting installation | Can sign fabricated data with its own key. Team access must remain scoped even if its input is hostile |
| Dependency or artifact supplier | Can influence code that runs during builds, installation or a workload |
| Private database administrator | Can manage roles, change stored evidence and recover an owner. API-level role checks cannot constrain this administrator |

## 3. Findings

### T-AGENT-RCE — Remote command execution via the API

**Elevation of privilege · Critical**

The [agent router](../crates/darcbench-agent/src/server.rs) accepts a
profile and module identifiers that resolve against the compiled registry.
Run IDs use `run_` followed by 32 lowercase hex digits. The API has no
arbitrary shell, executable, script, path or target URL parameter. A
permitted workload can launch its own interpreter or container CLI. Those
calls use the restrictions in T-EXEC and T-CONTAINER.

### T-DASH-UNAUTH — Unauthenticated dashboard

**Information disclosure and elevation of privilege · Critical**

The default listener binds to `127.0.0.1`. Static UI assets, `/healthz` and
`/api/v1/meta` are public so a browser can load the interface and discover
capabilities. Inventory, reports, run state, events and workload actions
require authentication, including on loopback. The agent generates a random
256-bit access token on startup unless the operator supplies a fixed one.
A supplied token must be at least 32 printable ASCII bytes without
surrounding whitespace. The agent omits it from startup output. Protect
it from process listings and shell history and rotate it explicitly.
Prefer [a dedicated private file](OPERATIONS.md#as-a-systemd-service)
for a long-running service. Restrict access to the parent directory.

The agent speaks HTTP. A non-loopback bind exposes the listener to other
hosts and plaintext traffic discloses credentials. Prefer a protected
tunnel or a TLS proxy on a trusted origin. Inventory reveal requires
`include_sensitive=true`, a loopback bind and the access token presented as
a bearer header. Cookie and query authentication receive redacted inventory.
A proxy reaching a loopback listener can forward a bearer-authenticated
request, so control who can reach the proxy and protect its logs.

### T-CSRF — Cross-site request forgery starting or cancelling runs

**Tampering and denial of service · High**

Preflight, starting and cancelling a run require the access token in
`Authorization: Bearer`. A valid session cookie or legacy token in a query
grants read access. The agent emits no CORS permission headers.

`POST /api/v1/session` accepts authenticated readers. It sets
`darcbench_session_<id>` to a separate random secret generated for this server
process. The identifier is a truncated hash of that secret. It keeps agents
on different ports of one host from replacing each other's cookie. The server rejects that value as a mutation bearer. Browser
`EventSource` uses the cookie to read progress. The cookie has `HttpOnly`,
`SameSite=Strict` and `Max-Age=86400`. Restarting the server invalidates
the session secret. All readers of one process share it.

The cookie path defaults to `/`. A validated `X-Forwarded-Prefix` scopes
it to the public dashboard directory. Invalid prefixes fail session
creation. The first `X-Forwarded-Proto` value determines whether the cookie
gets `Secure`. Neither forwarding header authorises requests. A custom TLS
proxy must overwrite client values and pass the actual public scheme and
prefix. Cookie paths do not isolate untrusted applications on the same
origin.

### T-TOKEN-URL — Token leakage via the URL

**Information disclosure · High**

The generated bootstrap URL uses a `#token=` fragment. Browsers omit it
from HTTP requests. The [dashboard client](../apps/web/src/api.ts) reads it,
uses a bearer header to obtain the read-only cookie, retains the bearer in
memory for actions and removes the bootstrap parameters from the displayed
URL. The server sets `Referrer-Policy: no-referrer`.

Legacy `?token=` URLs still work. They can expose the full access token to
proxy logs and intermediaries. A party that learns this value can reuse it
as a mutation bearer. Terminal scrollback, command output including JSON,
copied URLs, browser extensions and logging of headers can also expose
secrets. Avoid recording access or cookie values.

### T-XSS — Script injection into the dashboard or a report

**Tampering and disclosure · High**

The local report escapes dynamic strings. The dashboard uses React's text
rendering and the fallback console uses DOM text nodes. The agent's content
security policy limits scripts and connections to the same origin, denies
framing and disallows object embedding. The offline history view projects
a subset of job fields, escapes `<` in embedded JSON, renders text with DOM
methods and pins its embedded script by hash. Keep the HTML private. It
contains the full set of exported rows even when printing just one pair.

### T-SSRF-METADATA — Cloud metadata endpoint access

**Information disclosure · High**

Discovery uses local information such as DMI. It has no cloud metadata
client. The network workload uses a compiled
[endpoint list](../crates/darcbench-modules/src/network_endpoints.rs).
Neither the agent API nor a submitted bundle supplies an arbitrary fetch
URL. The host resolver, network configuration and local runtime remain
trusted. External load tickets have a separate boundary described in
T-AMPLIFY.

### T-PATH — Path traversal and symlink attacks

**Tampering and elevation of privilege · High**

[State validation](../crates/darcbench-agent/src/config.rs) checks absolute
paths, directory ownership, writable ancestors and symbolic links before
preparing the state directory. A root-owned sticky ancestor such as
`/tmp` can contain a private directory. New directories are created
privately. `StatePath` restricts generated components. Regular agent files
must be owned, singly linked and protected from writes by other accounts.
Signing keys have additional restrictions in T-KEY.

[State removal](../crates/darcbench-agent/src/artifacts.rs) uses an
exclusive state lock. Runs and pruning also coordinate through an operation
lock. An index row alone cannot authorise removal. Uninstall checks the
managed-state marker, signing key, index if present, run directory IDs,
signatures and recognised files before deleting a selection. It rejects
an outstanding proxy receipt, unexpected entries and nonempty scratch or
external directories. Preview applies the same checks. Confirmation removes
individual files and empty directories. A late file can make removal fail
partway through. Keep backups of evidence and the identity you need.

These checks assume a trusted account. Path checks and later operations
are not a general sandbox against another process with that account's
authority. Avoid running the agent with unnecessary privileges.

### T-DISK — Filling the filesystem

**Denial of service · High**

[Preflight](../crates/darcbench-agent/src/preflight.rs) requires estimated
writes plus a 2 GiB margin on the state filesystem. Unknown or insufficient
space is blocking. Estimated logical writes and peak memory are planning
figures. Other processes, filesystem compression, storage layers and
concurrent use can change actual costs. Container daemon storage and the
private history database can live on other filesystems. Monitor each one.

### T-PROD — Degrading a live production server

**Denial of service · High**

Read-only discovery identifies hosting panels, services, listeners and
resource constraints. Preflight considers production likelihood and the
selected workloads. A missing or incomplete listener survey can conceal
live services. It raises production risk for load tests even when some
other listeners are visible. A complete survey covers only the current
network namespace. Operators still need to check colocated services.
Preflight reports estimated resource use and distinguishes
warnings from blocking findings. `--force` can acknowledge warnings.
Blocking findings still prevent a run. Resource limits and cancellation
reduce exposure but cannot guarantee the availability of colocated sites.

### T-CONFIG — Damaging existing server configuration

**Tampering and service disruption · Critical**

Discovery reads local state without modifying server or firewall rules.
Dashboard startup refuses reserved service ports and an occupied address.
The explicit [proxy command](../crates/darcbench-agent/src/proxy.rs) is
the exception for writing under a server configuration directory.

- Preview generates text. `proxy apply --confirm` stages a snippet at a
  fixed nginx or Apache location. Detected panel-managed hosts are refused.
  The command checks for existing managed files, backups and references.
  It locks the state and configuration directories, writes a recovery
  receipt before moving any original aside and records the backup digest.
  A gap in the reference scan prevents replacement of an existing file.
  Status and rollback use the same file checks. Status reports changes
  to either file without disclosing its contents or modifying the files.
- The generated prefix is a normalised absolute path with a trailing slash
  and a restricted alphabet. For a non-root prefix the snippet redirects
  the directory URL without its slash using HTTP 308. The proxy removes the
  public prefix upstream and overwrites `X-Forwarded-Prefix` and
  `X-Forwarded-Proto`. The agent still serves at `/` over loopback HTTP.
- An isolated validator can reject the snippet and trigger rollback.
  An unavailable validator leaves syntax unconfirmed. The operator reviews
  the snippet, controls the include inside the chosen virtual host,
  validates the live configuration and performs any reload. A reference
  scan cannot account for every custom include or generated configuration.
- Remove the operator-managed include before `proxy rollback --confirm`.
  `--force` skips the reference scan only. Rollback checks the recorded
  location, ownership, generated bytes and backup digest. Modified files,
  unverifiable legacy backups and failed restoration require manual review.
  Keep the receipt and backup until recovery succeeds.

An include can expose the dashboard on every hostname served by that
virtual host. Restrict access and protect the browser-facing connection.
See [ADR-0014](adr/0014-reverse-proxy-integration.md).

### T-EXEC — Executing a binary an attacker planted

**Elevation of privilege · Critical**

The [runtime executor](../crates/darcbench-modules/src/runtime_exec.rs)
uses declared absolute locations, checks ownership and write permissions
and invokes programs with argument vectors. It clears the inherited
environment. PHP and Node workloads use agent-provided scripts. Container
commands receive a private home and isolated configuration settings.
Cancellable calls use a separate process group with timeout and cleanup.
A detached descendant or work already submitted to a daemon can outlive the
client. Administrators must trust the installed programs and their system
configuration. See [ADR-0013](adr/0013-executing-a-discovered-runtime.md).

### T-CONTAINER — The container isolation tier

**Elevation of privilege, tampering and resource exhaustion · Critical**

Container runtime access can confer extensive host privileges. Treat the
daemon, its configuration and the preloaded images as trusted dependencies.
The [container implementation](../crates/darcbench-modules/src/container.rs)
applies the following controls.

| Boundary | Implementation and limit |
|---|---|
| Local runtime | Docker commands select `unix:///var/run/docker.sock`. Podman uses `--remote=false`. The client environment excludes inherited remote contexts, configuration and registry credentials |
| Images | Required image references are compiled in and pinned by digest. The operator preloads them separately. Local inspection precedes use and launches specify `--pull=never`. The deployment Dockerfile starts `FROM scratch` with build networking disabled |
| Privileges | Service containers use declared user IDs, drop all capabilities, request `no-new-privileges` and receive no host bind mount, device or privileged flag |
| Resource use | Memory, memory-plus-swap and PID limits are requested from the runtime. The service budget includes a 512 MiB tmpfs allowance. WordPress accounts for MariaDB, the web service and a concurrent WP-CLI container, a 3 GiB peak budget. Daemon caches and image layers can still consume disk |
| Ports | The harness requests publication on `127.0.0.1` only when needed and checks the reported binding. Local processes may reach a published port. PostgreSQL, Valkey and MariaDB publish no host database port |
| Networking | Standalone database services use `--network none`. WordPress uses a dedicated bridge for its stack and blocks external HTTP in WordPress. A bridge allows routing and supplies no outbound firewall. Disabling automatic pulls gives no general guarantee of zero daemon traffic |

**Cleanup limits.** Each module invocation gets a fresh
`com.getdarc.darcbench.run` label value. Cleanup checks resource identity
and ownership before removal. The agent does not sweep other runs or adopt
old resources using a shared label. Cancellation and normal error handling
attempt cleanup. A process abort, SIGKILL or an unavailable runtime can
leave containers, networks or image tags behind. Inspect the local runtime
and verify that the owning invocation has stopped before removing leftovers.
A label by itself proves neither inactivity nor exclusive control.

### T-DB — Destroying a production database

**Tampering · Critical**

Database and WordPress benchmarks use disposable fixtures. Their credentials
are fixture values. These modules accept no operator database address,
password or socket and have no fallback to a production database. Private
history uses a separate, explicitly configured PostgreSQL database. It
never acts as a benchmark target.

### T-PRIVATE — Private history and team isolation

**Disclosure, tampering and denial of service · High**

The [private service](../apps/control-plane/PRIVATE.md) uses a Unix socket
inside a private, owned directory. The agent checks the connected peer UID
against its own effective UID before transmitting a credential. Each
database connection checks role privileges and UTF-8 encoding. Commands
using an existing database also check schema version 1. PostgreSQL forces
row-level policies for uploads, runs, jobs and audit entries. Queries and
role checks also enforce team membership.

The API uses one bearer header, with no cookie login. Stored credentials are
hashed. One-use invitations expire after 15 minutes and require a proof
signed by the registered key. Rotation invalidates the previous credential
at commit. Local owner recovery locks the owner, verifies a preview bound
to the existing credential, creates and syncs a fresh private file and
records the recovery. It revokes that owner's active direct invitations.
An ambiguous commit requires checking the new key before discarding it.

Team admission serialises reservations. The first chunk reserves the
declared size. Uploads have an 8 MiB limit and 256 KiB chunks. Idle
reservations expire after 24 hours. The logical quota excludes orphaned
files, temporary copies, backups and database overhead. The API limits
concurrent handlers, request time and per-credential request rates.

Local publication uses a create-only staging file and an exclusive rename
before committing the database row. A client that disconnects after sending
an upload cannot interrupt it halfway. Retry and worker reads require an owned,
private, singly linked regular file of the expected size. A missing or
damaged object is quarantined for restoration and explicit retry. Back
up the database and object root together. A different valid directory can
cause quarantine because the service has no database-to-directory binding.

### T-SCORE-FRAUD — Faking a good result

**Spoofing and tampering · High**

The [validator](../crates/darcbench-report/src/validate.rs) checks the
bundle schema, run completion, clock ordering, build profile and reported
evidence. The strict path verifies the Ed25519 signature and recomputes
the original score using the model named in the bundle. An unsupported
source model, contradictory metric evidence or a score mismatch prevents
a successful rescore. Category coverage is derived from the recomputed
claim. Explicit custom selections and incomplete results are unranked.

The [evidence checks](../crates/darcbench-report/src/evidence.rs) can
recompute summaries where samples remain. Historical and summary-only
metrics have less evidence. A valid signature establishes what a key signed.
An operator can generate internally consistent false data with that key,
including a claimed executable digest and timestamps.

On Linux the agent hashes the executing file through `/proc/self/exe`
once per process. This preserves the original executable identity across
an atomic replacement during a run. Inaccessible bytes leave the field
absent. The release test also hashes the packaged executable independently
and checks the claim on a run interrupted after replacing a private copy.

Offline and private checks award at most `SelfReported`. Scores under
`dbs/0.3.0-dev` are uncalibrated. A public service with nonce redemption,
build checks and higher verification tiers is [design work](PUBLIC-RESULTS.md).
A release artifact attestation alone cannot prevent replay of old results.

### T-KEY — Agent signing key compromise

**Spoofing · High**

The [key manager](../crates/darcbench-report/src/signing.rs) creates a
fresh signing seed with exclusive creation and mode `0600`. Unix reads
use a nonblocking, no-follow open and check the opened descriptor for a
regular 32-byte file owned by the current UID with one link and no group or
other access. Debug output omits the private seed. Enrolment and uploads
send public keys and signatures. The seed stays local. A stolen key can
sign new claims, so protect backups as carefully as live state.

### T-PRIVACY — Leaking identifying data in a shared report

**Information disclosure · High**

The default inventory serializer redacts identifying fields. New signatures
cover redacted mount data. The reader preserves the original signed
representation for verification of older bundles. A legacy bundle that
signs private mount information cannot be safely redacted in place while
keeping its signature. Verify the original locally and use a redacted
report when appropriate. The agent refuses private upload of such a file.

Review free-form context, warnings, timestamps and hardware details before
sharing any report. Redaction is not anonymisation. Run IDs are random,
but the same signing key can link multiple results.

### Local CLI control

`run --local-control` creates a single Linux
[abstract Unix socket](https://man7.org/linux/man-pages/man7/unix.7.html)
for one run. Its name is discoverable and carries no file permissions.
Each end checks the kernel peer UID and compares the visible user namespace
with its own before exchanging application data. The state directory must
belong to the account. Treat all processes under that account as trusted.
They can query progress, request cancellation or impersonate the listener.
Use a dedicated account for unattended work.

One connection carries one short command. A cancellation requires the
current full run ID. It can only request a cooperative stop on the handle
owned by the listener. There is no command to launch work or read files.
Replies are provisional. Validate the published recording separately.
The server processes one request at a time with a 500 ms deadline and a
100 ms pause between connections. Local contention or name squatting can
still prevent monitoring or startup. Ordinary CLI runs have no such listener.

### T-DOS-STREAM — Resource exhaustion via slow SSE clients

**Denial of service · Medium**

Live event delivery uses bounded buffers. Sequence numbers allow clients
to discard duplicates. A lagging subscriber may lose the connection.
Reconnect with `Last-Event-ID`. A replay position outside the live buffer
returns `410 replay_unavailable` and requires fetching current state.
Stored runs use their event log. A signed bundle can survive independently
of that log. A bundle alone cannot demonstrate the contents of a missing
event stream. See the [event protocol](REALTIME-PROTOCOL.md).

### T-SUPPLY — Compromised dependency or release artifact

**Tampering and elevation of privilege · High**

[CI](../.github/workflows/ci.yml) checks the pinned Rust and pnpm versions,
locked Rust builds, the frozen web lockfile, Rust advisories, dependency
policy and high-severity web dependency findings. External workflow
actions are pinned to commits. The workspace forbids unsafe Rust in its
own crates. Native libraries, build scripts and external tools remain
dependencies that execute with the build account's privileges.

The [release workflow](../.github/workflows/release.yml) keeps source
builds and native execution on read-only runners. The publishing job
checks archive and executable hashes against the tested inputs, verifies
the tag and requests provenance for both archives and both manifests.
Use the [release verification procedure](RELEASE-STRATEGY.md) with actual
published files. Checksums from the same untrusted source cannot
authenticate a download. Each candidate archive carries a target-specific
CycloneDX inventory and third-party notices. A component list does not
authenticate a build. Independent rebuild comparisons remain open.

### T-MODULE — Malicious third-party module

**Elevation of privilege · High**

The registry contains compiled modules. It has no dynamic loader.
[ADR-0006](adr/0006-module-isolation.md) describes isolation requirements
for possible future extensions. The Phase 8 design calls for signed
manifests, integrity hashes, declared resource bounds and sandboxing with
seccomp, namespaces and cgroups. Third-party modules are excluded from
the official total.

### T-AMPLIFY — Using DARCBench to attack third parties

**Denial of service · High**

Ordinary HTTP workloads target fixtures created by the harness. The network
module uses [compiled measurement APIs](BENCHMARK-METHODOLOGY.md#network).
Network 4.0.1 accepts no URL or target parameter. It requests at most
70 downloads per run, paces each group, follows no redirect and stops
after a rejected HTTP status. In-flight requests can have reached the
service before the rejection. The 512 MiB allowance covers HTTP response
bytes read by the application. Network overhead can increase real traffic,
and multiple installations or NAT clients can share a provider's quota.
Use default Quick or Standard Local to avoid external measurement traffic.

External mode adds a separate trust boundary.
The operator carries a ticket issued by `web-target` to `web-drive`. Treat
the entire ticket as a secret from a trusted machine. The ticket contains
the destination, control endpoint and session credential. It can also carry
a certificate for TLS. Encoding the ticket for transport provides no
authentication of its sender. Accept tickets only from targets you control
through a trusted channel.

### T-EXPOSE — The benchmark origin reachable by strangers

**Disclosure and denial of service · High**

An external target binds a specific interface and requires a session
credential. It refuses wildcard addresses. The origin checks the token
before serving objects, bounds concurrent connections and enforces request
header deadlines. Over TLS a deadline also covers the handshake and each
response, however slowly the peer moves bytes. The control listener serves
one peer at a time and gives it three seconds to present the token. The
target limits session lifetime to 30 seconds through four hours. The
generator checks a fresh proof of the ticket at the object listener before
each phase. Object requests and control reports use
different credentials derived from the ticket. Plain HTTP exposes those
credentials on their respective channels. Use TLS or a trusted private
network and protect ticket output from logs and shell history.

Each issued target session shares a 512 MiB object body allowance across
connections. The origin reserves the whole body before writing it. A
concurrent reservation can alter both the remaining time and byte budget,
so the origin checks both again on contention. Failed writes consume their
reservation. The allowance excludes requests, headers, control messages,
TLS and transport overhead. It cannot establish a billing limit.

### T-EXT-FRAUD — A dishonest external generator

**Spoofing and tampering · Medium**

The [external protocol](../crates/darcbench-protocol/src/external.rs)
checks the session identifier and reconciles reported request counts,
including warm-ups, against responses served by the origin. A bounded
allowance covers requests in flight. This constrains the reported totals.
It cannot independently validate latency percentiles or the distribution
of failures among shapes. Trust in the generator remains necessary.

## 4. Residual risks

Local operators and administrators retain broad authority. A production
benchmark can affect other workloads. A proxy can widen exposure, a daemon
can outlive its caller and a private object store can drift from its
database. Review these boundaries before enabling the corresponding
features. Keep uncalibrated results out of rankings.

## 5. Reporting

Follow the [security policy](../SECURITY.md) and send vulnerability reports
privately to `security@getdarc.com`.
