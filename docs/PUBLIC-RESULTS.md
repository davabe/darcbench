# Public results on darcbench.com

**Design status.** The local `0.3.0-rc.1` candidate preparation includes
offline validation and a [private history preview](../apps/control-plane/PRIVATE.md).
Public submission, share links, nonce issuance, provider claims, disputes and
leaderboards remain proposed work. This document describes the evidence those
features would need. It grants no public rank or verification tier.

## 1. What a result represents

A result describes one run on one machine. Two machines with the same CPU
can have different storage, resource limits, networking and service
configurations. A model or provider summary would be a separate view over
identified runs, with sample size and spread. See the
[competitive analysis](COMPETITIVE-ANALYSIS.md) for the comparability limits
of different measurement methods.

## 2. Evidence available today

The agent signs a `darcbench.bundle/1` document using Ed25519 over DARCBench
Canonical JSON (DCJ/1). The signed data includes measurements, environment,
run metadata, scores and the agent's verdict. The signature identifies a
key and protects the signed representation. An operator who controls that
key and machine can fabricate measurements and sign them.

The [offline worker](../apps/control-plane/README.md) checks the signature,
verifies the source model's score calculation and checks retained samples
against their summaries. Metrics with no retained repetitions are counted
separately. The worker derives a local state and, on success, a separate
card under the requested model. It preserves the original card. An unknown
source model or contradictory evidence prevents a successful rescore.

The private service accepts explicit uploads from enrolled agents over a
local Unix socket. It binds the signing key to the agent's team credential,
checks the compact redacted representation and queues validation. The
transfer ID covers the exact transmitted bytes. A second digest identifies
the complete canonical bundle. Team-scoped uniqueness and resumable
transfers prevent duplicate storage of the same submission within the
team. They cannot establish when the machine did the work.

The [private API](../apps/control-plane/openapi.yaml) compares two processed
runs under the current model and returns `rankable: false`. Its HTML export
offers an unranked comparison and a view of the original and recalculated
cards for one run. Neither the API nor the offline worker promotes a result
beyond `SelfReported`. See [ADR-0008](adr/0008-result-verification.md).

## 3. Proposed publication tiers

`ResultState` already names the states. The publication checks for the higher
tiers still need a public service, calibrated scores and the controls below.

| State | Meaning in the design | Eligible for ranking after launch |
|---|---|---|
| `Local` | Local evidence | No |
| `SelfReported` | Signed by the submitting installation | No |
| `Validated` | Server verification and recomputation succeeded for an eligible standard result | Within a comparable partition |
| `Verified` | Validated, with a redeemed challenge and a matching published build digest | Within a comparable partition |
| `Official` | Verified under DARCBench-controlled provisioning | Within a comparable partition |
| `Invalid` | Failed validation | No |
| `Partial` | Incomplete evidence or a condition precluding a standard result | No |
| `Custom` | Non-standard selection or parameters | No |

Every public row would disclose its tier. A release attestation authenticates
a release artifact. It cannot establish that a particular host ran that
artifact, used the reported settings or generated honest measurements.

## 4. Proposed submission path

The design allows anonymous submissions at the lower tiers. Accounts would
support claims, disputes and access to verification tokens. The exact
policy for anonymous challenge requests is open. The agent initiates the
exchange, as in [ADR-0010](adr/0010-control-plane-deployment.md). A public
service would have no reason to connect back to an agent.

1. For a verified submission, request a short-lived, single-use nonce and
   run token before measurement. Include the nonce in the signed run record.
2. Submit one signed bundle. A bounded intake checks the representation,
   signature and size, then returns a submission ID for queued work.
3. A worker checks evidence, recomputes the source card and derives the
   appropriate tier. The transaction publishing the result also redeems
   the nonce so concurrent requests cannot spend it twice.
4. A missing, expired or spent nonce rules out `Verified`. A result that
   independently meets the requirements of a lower tier can retain it.
   A bad signature or score mismatch fails validation.

These are proposed operations. The current enrolment proof signs a digest of
an invitation to join a private team. That proof authenticates enrolment
only. It provides no freshness guarantee for a benchmark run.

### Build identity

The agent already records an optional `meta.agent_build_hash` when it can
read its executable. A future verifier would compare that signed claim to
the extracted binary digest in an authenticated `AGENT-BUILD-HASHES`
manifest. The archive digest is different. The [release workflow](RELEASE-STRATEGY.md)
also covers the manifests and archives with build provenance when publishing.

A modified agent can report a known hash. Matching it checks consistency
with a published build claim. Proving execution or memory integrity would
require additional trust outside the submitted bundle. DARCBench does not
require hardware attestation.

## 5. Public intake and privacy

The private Unix service assumes trusted local administrators. Its limits
and team roles alone would be insufficient for anonymous internet traffic.
The proposed public intake would apply these controls in order.

1. Bound the body while reading, regardless of the declared content length.
   If compression is accepted, enforce a separate incremental limit on
   decompressed bytes.
2. Bound the number and size of modules, metrics and samples, then check
   signatures before accepting queued work. Run rescoring in workers.
3. Limit requests per source IP, signing key and challenge. Bound queue
   growth and report backpressure to clients. Headless CLI clients preclude
   interactive challenges as a general solution.
4. Treat every submitted field as untrusted data. Never execute or fetch a
   reference from a bundle. Keep generated paths independent of user input,
   parameterise queries and escape displayed text.
5. Keep public sharing opt-in. Derive a restricted public projection on the
   server, with [redaction](PRIVACY.md) applied independently. A private
   bundle can still contain identifying details in warnings and custom
   context. Preserve the original in protected storage for verification.

## 6. Leaderboard design

Partition by scoring model, eligible standard profile, host scope and full
build target. Check workload versions, the category's contributing modules
and recorded comparability facts. A web score with PHP and one without it
describe different workloads. A profile match alone cannot resolve that
difference. A new model creates a new labelled partition and retains the
original results.

A row should show the verification tier, model, workload coverage, category
scores, total and balance. Show the weak-link cap when it affected the total.
Two equal totals can reflect very different bottlenecks.

[Commercial strategy](COMMERCIAL-STRATEGY.md) calls for public challenges,
responses and invalidations with supporting evidence. The public evidence
format and consent process must address the privacy of signed originals
before any dispute route opens. The current private service exposes no
public evidence or dispute endpoint.

## 7. Sequencing

| Work | Dependency and current status |
|---|---|
| Methodology, release and report documentation | Can be published independently of submissions |
| Phase 5 private history | Local preview with team credentials, resumable uploads, object storage, jobs and unranked exports. Remote transport and opt-in share links remain future work |
| Calibration | `dbs/0.2.0-dev` uses provisional anchors. The [calibration runbook](CALIBRATION-RUNBOOK.md) describes the reference measurements for `dbs/1.0.0` |
| Phase 6 public ranking | Requires calibration, nonce and run-token handling, release build checks and the public intake controls above |

The [roadmap](ROADMAP.md) keeps calibration and the public verification
work separate. Preparing a pre-1.0 release candidate satisfies neither.
Public API documentation, the signed nonce field, declared provider and
plan metadata and a public verifier remain distinct from the private API.

## 8. Product and operator identifiers

`darcbench.com` identifies the product, its documentation and the proposed
results site. `getdarc.com` identifies the organisation behind it, including
the [security contact](../SECURITY.md). The container runtime uses the
reverse-DNS label key `com.getdarc.darcbench.run` with a fresh value per
module invocation. That value scopes cleanup to the creating invocation.
A label from a previous run, including the older shared
`com.getdarc.darcbench.owned` label, cannot establish that the owner has
stopped. There is no automatic sweep across runs. See the
[container threat model](THREAT-MODEL.md).

The local HTML report remains a self-contained offline artifact. A future
site would render a separate authorised projection. Opening the local
report does not upload it.

## 9. Open questions

- Which accounts can request challenges, and at what rates?
- How should a successful dispute appear alongside an invalidated result?
- How can renamed provider plans remain identifiable across runs?
- What evidence would establish the trust level of a result forwarded
  from a self-hosted control plane?
