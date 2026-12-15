# Security policy

## Reporting a vulnerability

**Email `security@getdarc.com`.** Please avoid opening a public issue.
Include the affected version, impact and reproduction steps. A minimal
example helps. Remove credentials, bootstrap URLs, session tickets and
private measurements before sharing logs.

We aim to acknowledge reports within 3 working days, provide an initial
assessment within 10 and fix or document a mitigation for critical issues
within 30. We will keep you updated if these targets slip. We will credit
you in the advisory unless you prefer otherwise. There is currently no bug
bounty.

## Supported versions

Before 1.0, only the latest release is supported. After 1.0, support covers
the current major and the previous minor. Preparing `0.3.0-rc.1` locally
leaves the supported release unchanged.

## Threat model

The [threat model](docs/THREAT-MODEL.md) describes the agent, optional
workloads, the [private history service](apps/control-plane/PRIVATE.md)
and their trust boundaries. The [release strategy](docs/RELEASE-STRATEGY.md)
distinguishes local checks from published artifact verification.

## In scope

- Command injection, path traversal, privilege escalation and unauthorised
  changes to host files, proxy configuration or container resources.
- Bypassing authentication, team isolation or permission checks, including
  starting or cancelling runs through a read-only session.
- Script injection in the dashboard, generated reports or private history.
- Signature forgery, accepting altered evidence or misrepresenting the
  verification level of a run.
- Disclosure of credentials or identifying data covered by redaction.
- Steering network traffic to an unintended destination or bypassing
  workload limits.

## Security properties we commit to

Regressions in these properties are security bugs.

1. The agent API selects compiled modules and validates identifiers. It
   accepts no arbitrary command, executable path, shell script or target URL.
2. The dashboard shell, health check and capability metadata can load
   without credentials. Inventory, runs, events and reports require them.
   Preflight, starting and cancelling runs require the access token in the
   `Authorization` header. A separate session cookie grants read access.
   Revealing identifying inventory also requires the bearer header, an
   explicit request and a loopback bind. A tunnel can reach a loopback
   listener. Keep the forwarded origin private.
3. Discovery uses local information. It does not query cloud metadata
   services. The network module uses compiled endpoints. External driving
   is an explicit CLI operation with a session ticket.
4. Storage workloads use files. They never write raw block devices.
5. Normal runs leave web server, hosting panel and firewall configuration
   alone. The explicit proxy commands can stage and roll back a recorded
   snippet. The operator controls includes and reloads.
6. Identifying inventory values are redacted by default. The agent creates
   its signing key with mode `0600` and keeps the private seed out of
   logs and uploads.
7. Workspace crates forbid `unsafe` Rust.

## Known limits

- The default bootstrap URL contains a secret in its `#token=` fragment.
  Browsers omit fragments from HTTP requests. Terminal history, captured
  output, copied links and browser extensions can expose it. The legacy
  query form can also reach proxy logs. Protect the full URL. The bearer
  remains valid after the session exchange. A supplied bearer stays out
  of the startup message and remains usable across restarts until rotated.
- Treat external session tickets like credentials. Accept them only from
  a trusted target through a private channel. Plain HTTP exposes credentials
  to observers on the path.
- Benchmarks consume resources and can affect live applications. A local
  container runtime remains trusted. Abrupt termination can leave resources
  requiring operator cleanup.
- A machine owner can fabricate measurements and sign them. Local verification
  and private rescoring grant at most `SelfReported`. The development model
  remains uncalibrated. Neither workflow publishes a ranking.
