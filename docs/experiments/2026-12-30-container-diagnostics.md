# What gets signed when a service fails?

A service can exit successfully without passing a readiness probe. Its
logs and the container CLI's own diagnostics can include private text.
The question here is what a saved run, summary or subsequent upload
exposes. The timings of these tests carry no performance claim.

## Setup

Boot a disposable Linux guest under QEMU TCG with no external interface,
host filesystem or persistent engine state. Use a regular account for
the agent and a fresh Docker daemon with the images from the compiled
allowlist. Check the agent hash and image identities inside the guest.
Use two virtual CPUs, 6 GiB of RAM for Valkey and image deployment, and
9 GiB for WordPress. Keep the same cgroup controls and preflight checks
as for an ordinary run.

For fault injection only, install a test adapter in the guest before
boot. Limit it to the expected local socket, guest account and one
named case. Record the selected intervention separately from the
agent. Require an empty engine after cleanup, including anonymous
volumes and any custom network. Keep original signed results private.

## Startup and legacy readers

1. Stop the labelled Valkey instance before the first readiness ping,
   after checking that it is the single owned service and matches the
   pinned image. When asked for logs, prepend an inert test marker.
   An earlier stop, before the cgroup observation, exercises a different
   refusal and does not test readiness.
2. The control at `e70d303` requested logs and signed the marker in
   the module error and failure event. The new producer requested no
   logs. It reported the terminal state and exit code, including a
   clean service exit with status zero. Both runs failed with no metrics.
   Both retained consistent signatures and recordings. Verification
   returned 3 for an invalid performance result.
3. Read the *same original files* on both readers in separate private
   state directories. Test the CLI, then start a token-protected
   loopback server. Search the responses for the exact marker without
   publishing their contents.

| Reader surface | Control reading the original | Updated reader reading the original |
|---|---|---|
| Raw JSON from `report` | Marker visible | Export refused |
| Bundle API | Marker visible | HTTP 409 |
| Saved events and recording API | Marker visible | HTTP 409, also for a cursor beyond the last event |
| Compact review | Marker visible | HTTP 200 with the error replaced by a notice |
| HTML, diagnostics, timeline, status, verification, list, summary | Marker absent | Marker absent |

The corrected recording remained readable on every surface. Test the
upload boundary separately with a locally signed synthetic failure.
A listening Unix socket must receive no client connection. Sending
the same test bytes directly to a disposable private history service
must return 422 with no committed object or reserved quota. The
[private integration test](../../apps/control-plane/tests/private.py)
checks both cases. This recognises specific historical error messages,
with the [limits of that check](../PRIVACY.md#container-diagnostics).

## Repeatability and readiness

An emulated WordPress run stopped during startup with exit 1. The
original recording did not identify which service exited. Repeat the
same plan four times in one boot with independent run directories.
Between attempts check that the service containers, volumes and custom
networks have been removed. All four attempts returned five metrics
each and passed signature, event and score checks. One reported high
variance in the administration dashboard. This leaves the original
startup cause unresolved.

The command double for both engines separates an exit code of 137
from explicit confirmation of an out-of-memory kill. Failed, ambiguous
and warning-bearing replies keep the exit status without attributing a
cause. Further tests delay the readiness command or the inspection
beyond the shared budget and cancel at each stage. Confirm that an
expired budget starts no new probe and that cancellation still retires
the owned service.

Exercise the two WordPress startup steps in separate attempts. After
the agent checks the service limits, stop the selected disposable
container at the first in-service probe. Verify its owner and pinned
image before each intervention. Both containers exited with status
137 and a false memory-kill flag. The recording distinguished database
startup from web startup.

In a third attempt, constrain only the disposable MariaDB container
to 16 MiB during initialization. Docker recorded a memory kill and
reported exit 1. The agent preserved both facts. All three attempts
produced zero metrics and consistent failure recordings. No service
logs were requested. The positive memory flag in the controlled run
cannot establish the cause of the earlier uninstrumented exit.

## Partial work

- Stop Valkey after both GET phases, immediately before SET. The
  interruption kept two rate windows for inspection and zero metrics.
- Limit the output file of the export child in the deployment test.
  The module kept five independent metrics, reported an unsuccessful
  save, skipped load and withheld both archive measurements. Normal
  completion and verification accepted this degraded result. A caller
  requiring complete coverage must check that separately.
- Supply an empty input stream to the real WP-CLI import. No usable
  receipt reached the agent and the site produced zero metrics.
- Duplicate the genuine receipt on a second run after WP-CLI has
  installed the fixture. The control accepted the duplicate and reported
  all five metrics. The updated agent refused the ambiguous receipt before
  timing requests. The recording showed zero metrics, no total and a
  failed module. Verification found a consistent invalid recording.

The tests cover Docker under emulation. The command double exercises
Docker and Podman response formats. It does not establish runtime or
performance parity on physical hosts.

## Strict exit policy and score inputs

On a separate boot, apply the same size limit to the image export
process and run with `--require-all`. The command exits 1. The consistent
recording still verifies with exit 0. Exactly five inputs in
`report --score --json` carry the degraded marker. The build application
has no score and lists the affected module as degraded.

With PostgreSQL, a scheduled phase can fall behind under emulation.
The strict run kept all twelve measurements and the saturation warning.
It exited 1 and verification exited 0. Every input in the Database
category carried the degraded marker. The database application withheld
its score. An integrity check and a complete workload plan answer
different questions.

## Scheduled latency

Replay both latency phases from three signed PostgreSQL runs under
emulation. Independently walk each client's sequence numbers and verify
the transaction count. Sum scheduled latency and lag as integers.
Subtract lag in each row, sort each of the three columns independently
and take one-based rank `ceil(0.95 × N)` for at least 20 rows.

Across the six phases the terminal, generated HTML, machine-readable
diagnostics and recording API agreed with this calculation. Two
interrupted runs produced no timing distribution. A separate test
uses constant 12 ms scheduled latency and equal numbers of 0 and
10 ms dispatch lags. The observed p95 after dispatch is 12 ms.
Subtracting the two marginal p95 values would incorrectly give 2 ms.

The emulated workload exercises backlog and disclosure rules. It
provides no physical database reference value.
