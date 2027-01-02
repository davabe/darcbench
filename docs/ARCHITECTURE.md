# DARCBench architecture

This document describes the local `0.3.0-rc.3` Linux candidate. The
[architecture decision records](adr/README.md) preserve the decisions and
trade-offs behind earlier phases.

## 1. System context

```mermaid
flowchart LR
  Operator([Operator])
  Browser[Browser]
  subgraph Server["Server under test"]
    Agent["darcbench<br/>CLI and optional dashboard"]
    Modules["Compiled module registry"]
    Local["Optional runtimes and containers"]
    State[("State directory<br/>bundles, logs, index and key")]
    Agent --> Modules
    Modules --> Local
    Agent --> State
  end
  CP["Optional private history service"]
  Operator -->|SSH or CLI| Agent
  Operator --> Browser
  Browser -->|"HTTP and SSE via loopback, tunnel or proxy"| Agent
  Agent -.->|"Explicit bundle upload via Unix socket"| CP
```

`darcbench run` and `darcbench serve` work without an account. Neither
automatically contacts a DARCBench service. Workload traffic depends on the
selection. The `quick` preset uses compute, memory and storage. `standard` and
`deep` include an external network test. `standard-local` keeps Standard
sampling while omitting that transfer and classifies the selection as custom.
The separate `web-target` and `web-drive` commands require explicit session
setup and authorisation. See the [threat model](THREAT-MODEL.md).

Private history is opt-in. `darcbench connect` supports identity, enrolment,
upload and cancellation of an incomplete transfer over a local Unix socket.
The Linux agent checks the server peer UID against its effective UID before
sending a credential. The operator supplies a signed bundle explicitly.
[Private operation](../apps/control-plane/PRIVATE.md) covers credential
handling, resumable uploads and worker verification. The service has no
remote run initiation or public submission interface.

## 2. Components

| Component | Language | Responsibility |
|---|---|---|
| `darcbench-protocol` | Rust | IDs, wire types, events, metrics, statistics and result states |
| `darcbench-inventory` | Rust | Host discovery, redaction and telemetry sampling |
| `darcbench-scoring` | Rust | Normalisation, aggregation, composites and versioned scoring |
| `darcbench-core` | Rust | Portable module contract, timing harness, `cpu.mixed` and `memory.bandwidth` shared by both product lines under [ADR-0015](adr/0015-two-product-lines-one-engine.md) |
| `darcbench-characterise` | Rust | Raw repetition CSV for engine characterisation without scoring |
| `darcbench-modules` | Rust | Linux workload registry, server workloads, interpreter execution and container control |
| `darcbench-report` | Rust | Canonical JSON, bundle signing, validation, diagnostics and HTML rendering |
| `darcbench-agent` | Rust | CLI, HTTP API, embedded UI, orchestration, preflight, run artifacts and SQLite index |
| `apps/web` | TypeScript / React | Dashboard built before compiling the agent |
| `apps/control-plane` | Rust | Offline batch checks, private history service and worker |

`protocol` has no workspace dependencies. `scoring` depends on `protocol`
within the workspace. The private worker can validate evidence without
depending on the agent or executing the workload.

## 3. Why Rust, and why one binary

[ADR-0001](adr/0001-agent-language.md) records the choice of Rust for control
over allocation, timing and distribution. The workspace forbids unsafe Rust
in its own crates. The [static build](../scripts/build-static.sh) targets
Linux musl on x86-64 and arm64 and links bundled SQLite. A normal Cargo build
uses the selected host target.

The [static linker wrapper](../scripts/static-linker.py) adds an empty,
retained section with 4 KiB alignment after each of the seven project
objects in the final agent link. The pinned ThinLTO build produces one
such object per project crate. Their order stays intact. For example,
changing the size of an HTTP handler can move the next crate's code by
a multiple of 4096 bytes while preserving its offset modulo 4096.
The boundary contains no executable instructions. Ordinary alignment
padding can increase the file size.

The wrapper reads the link map and checks the input order, occupied code
ranges, boundaries and start of every subsequent project object. The build
then compares the digest of the checked executable with Cargo's output.
A new workspace dependency or compiler can change the object names or
section layout. Review the map and [tests](../scripts/test-static-linker.py)
before accepting such a change. Normal Cargo builds, compiler probes and
the standalone JSON timing example use their usual layout.

`crates/darcbench-agent/build.rs` embeds files from `apps/web/dist`. Without
a web build the agent serves a built-in console. Both run without a separate
web server. The portable measurements run in-process. Linux server workloads
can invoke additional trusted programs as described below.

### Workload prerequisites

The [registry](../crates/darcbench-modules/src/registry.rs) includes
`php.runtime` and `node.runtime` in `web` and `deep`. The four container
workloads belong to `deep`. An explicit list selects a custom run. To inspect
the resource estimates for a subset without running it, use `doctor`.

```bash
darcbench doctor --profile web --modules php.runtime,node.runtime
darcbench doctor --profile deep --modules database.oltp,database.cache,wordpress.site,deployment.container
```

**PHP and Node.** Inventory collection never starts an interpreter. When a
runtime module runs, it searches a compiled list of absolute paths. It checks
that the executable and its ancestors are root-owned and protected against
group and other writes. It invokes a bundled script in a private scratch
directory. The command
uses fixed arguments, a cleared environment and bounded waits. On Linux the
agent can stop the child process group during cancellation. A process that
deliberately detaches can escape that group. See
[ADR-0013](adr/0013-executing-a-discovered-runtime.md).

PHP uses the installed CLI. Its version, SAPI and OPcache state affect
comparisons. The Node workload records Node and V8 details. Compare matching
runtime configurations and check the signed comparability facts. The web
application's Node build requirements apply separately to building the UI.

**Containers.** The client candidates are Docker and Podman in `/usr/bin`
or `/usr/local/bin`. Docker selects `unix:///var/run/docker.sock` and Podman
uses `--remote=false`. Commands start with a cleared environment and private
client configuration, excluding inherited remote contexts and registry
credentials. The runtime, its administrator and its images remain trusted.
Access to a container daemon can confer extensive host privileges.

Preload the exact digest references from
[`ALLOWED_IMAGES`](../crates/darcbench-modules/src/container.rs) in the
selected local runtime before running a workload. A tag alone is insufficient.
The harness checks local images and launches containers with `--pull=never`.
Image acquisition is a separate operator action and its traffic falls outside
the run estimates.

| Workload | Required image keys | Resource and network scope |
|---|---|---|
| [`database.oltp`](../benchmarks/database/database.oltp.json) | `postgres` | PostgreSQL on tmpfs, 1 GiB container budget, no host database port |
| [`database.cache`](../benchmarks/database/database.cache.json) | `valkey` | Valkey on tmpfs, 1 GiB container budget, no host cache port |
| [`wordpress.site`](../benchmarks/wordpress/wordpress.site.json) | `mariadb`, `wordpress`, `wordpress-cli` | 3 GiB for up to three concurrent containers, dedicated bridge and loopback web port |
| [`deployment.container`](../benchmarks/deployment/deployment.container.json) | `busybox` | Build from `scratch` with networking disabled. Startup and health phases use the preloaded image, one 1 GiB container at a time |

These are container budgets. Allow additional space for the daemon, image
layers and caches. Standalone databases use `--network none`. Where an HTTP
probe needs a host port, the harness asks for a dynamic `127.0.0.1` binding
and checks the runtime's answer. Other local processes may reach that port.
The WordPress bridge permits routing. WordPress blocks external application
HTTP, but the bridge and daemon have no general egress restriction imposed by
the agent.

Each invocation uses a fresh `com.getdarc.darcbench.run` label value.
Cleanup on return, failure or cancellation targets that invocation's resources.
There is no global reaper. A crash, forced termination or runtime failure can
leave resources behind. Inspect the exact label value and confirm ownership
and inactivity before manual removal. A shared label key alone also matches
active runs.

## 4. Run lifecycle

```mermaid
sequenceDiagram
  participant B as Browser
  participant S as HTTP server
  participant M as RunManager
  participant T as Telemetry task
  participant W as Blocking worker
  B->>S: POST /api/v1/preflight (bearer)
  S-->>B: Estimated resources and findings
  B->>S: POST /api/v1/runs (bearer)
  S->>M: start(plan, force)
  S-->>B: 202 and run_id
  B->>S: GET /api/v1/runs/{id}/events (SSE, cookie)
  M->>M: run.created and preflight
  alt preflight accepted
    M->>T: Start periodic telemetry
    loop Each planned module and cycle
      M->>W: spawn_blocking(module.run)
      W-->>M: Reporter samples and warnings
      T-->>M: Telemetry
      W-->>M: Module outcome
      M->>M: Record result and provisional score
    end
    M->>T: Stop sampling
  else preflight blocked
    M->>M: Mark failed
  end
  M->>M: Final score, validation and signature
  alt artifacts committed
    M-->>S: report.generated and run.completed
  else signing or storage failed
    M-->>S: run.completed with failed state
  end
```

The authenticated `GET /api/v1/profiles` and `GET /api/v1/modules` endpoints
expose the available choices. Both POST endpoints accept a JSON plan with
optional `profile`, `modules` and `duration_minutes` fields. The default
profile is `quick`. The duration override applies to `endurance` and makes
the result custom. A `force` flag on run creation can acknowledge warnings.
Preview leaves that override off.

Preview is optional and execution repeats preflight. Acceptance by the HTTP
handler reserves a run slot. A subsequent blocking finding can still fail
the run. `spawn_blocking` keeps module code off the asynchronous executor.
It does not reserve host CPU time for the dashboard.

`RunManager` claims one active slot and the state marker lock excludes runs
and pruning across cooperating processes using that state directory. An
idle dashboard permits CLI runs. Other state roots and unrelated processes
can still compete for resources.

An authenticated `POST /api/v1/runs/{run_id}/cancel` with the bearer header
signals the runner. Normal finalisation preserves
available evidence with the interrupted outcome. A crash, signing failure or
storage error can prevent durable publication. The agent announces a generated
report only after all three run artifacts are visible. Once the directory
rename succeeds, live readers, history and replay keep the same signed run
even if syncing the parent directory fails. In that case the agent logs an
error, the live summary carries `durability_unconfirmed` and a completed CLI
run exits 1 after writing its normal output. Cancellation retains exit 130.

## 5. Trust boundaries

The shell and static assets, health check and metadata are public. The
dashboard exchanges a private URL fragment for a separate read-only session
cookie. The bearer header authorises preflight, run creation and cancellation.
A request for sensitive inventory also requires a loopback bind. Proxying a
loopback agent extends access to that origin. See
[dashboard access](INSTALLER-AND-DISCOVERY.md#dashboard-access).

The API resolves profile and module IDs through a compiled registry. The
request supplies no shell program, arbitrary interpreter path, image reference
or database endpoint. A permitted module can still execute a trusted runtime,
provision services, write data or generate traffic. See the
[threat model](THREAT-MODEL.md) for those separate boundaries.

## 6. Real-time transport

[ADR-0004](adr/0004-realtime-transport.md) selected Server-Sent Events for
agent-to-browser progress and ordinary HTTP requests for control. Live
subscriptions replay from a bounded queue. A separate complete run record
feeds the signed digest and the stored log. The
[real-time protocol](REALTIME-PROTOCOL.md) defines replay, disconnects and
verification of the terminal records.

## 7. Evidence and scores

The [data model](DATA-MODEL.md) separates retained measurements and runtime
context from versioned scores. The signature covers the canonical bundle
except the signature itself. Verification checks that signature, available
sample evidence and the derived scores. Summary-only metrics limit independent
reconstruction. A local signature identifies a key and offers no proof that
the installation is honest. Scores in this candidate remain uncalibrated.

## 8. Storage

[ADR-0005](adr/0005-database-and-storage.md) selected SQLite for local
metadata and PostgreSQL with separate object storage for connected operation.
The first standalone implementation scanned run directories directly. The
current local index is a derived projection of signed bundles.

| Data | Standalone | Private history |
|---|---|---|
| Evidence | `runs/<run_id>/bundle.json`, `report.html` and `events.ndjson` | Explicitly uploaded signed bundle in a private object directory |
| Signing identity | Local `agent.key`, created with mode `0600` | Enrolled public key |
| Metadata | SQLite `index.db`, schema 7 | PostgreSQL |

## 9. Extensibility

The [module contract](BENCHMARK-MODULE-SPEC.md) describes versioned workloads,
resource estimates, comparability and validation. The registry is compiled
into the binary. The extension model in [ADR-0006](adr/0006-module-isolation.md)
keeps third-party modules outside the official total. The current agent
offers no dynamic module loader.

## 10. Operational boundaries

- Discovery reads local evidence and avoids cloud metadata endpoints.
- The optional [proxy workflow](INSTALLER-AND-DISCOVERY.md#reverse-proxy)
  stages a single fixed-path snippet with a receipt and rollback checks.
  The operator controls virtual-host edits and reloads.
- Standalone operation sends no automatic analytics, updates or crash reports.
  `network.transfer` contacts compiled measurement endpoints under a declared
  traffic budget. The selected workload and its prerequisites determine which
  connections can occur.
