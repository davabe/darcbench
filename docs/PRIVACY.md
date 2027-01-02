# Privacy

## Before sharing a result

Keep the run directory private. Review the inventory, timestamps, module
context, warnings, paths, event stream and rendered report before disclosing
any of them. An installation public key, a distinctive hardware profile,
an unusual service mix or the timing of an incident can link a result to
a machine or account. Redaction reduces disclosure. It cannot guarantee
anonymity.

## Inventory and reports

| Data | Handling by this agent |
|---|---|
| Hostname and interface MAC addresses | Collected as `Sensitive<String>`. Default serialization and debug formatting redact them. Signing replaces them with `[redacted]`. |
| Network interface names | Visible, except a name that contains a hardware address. That covers names such as `enx001a2b3c4d5e`, with a two-letter type, `x` and twelve hexadecimal digits, and any name that contains the interface's own address. Default output and signing replace them with a numbered name such as `enx-redacted-0`, and use the same replacement for the primary interface. Reveal shows the original. Other locally assigned names can themselves identify a host. |
| Device names and models, storage transport and interface capabilities | Visible. Locally assigned names can themselves identify a host. |
| Mounts | Linux mount tables are read locally. The collector drops mount sources and retains only selected filesystem types, fixed system targets and allow-listed flags. Other paths and arbitrary option values stay out of the new mount inventory, including under Reveal. |
| Hardware, OS, kernel, virtualization, DMI vendor and product | Visible, including CPU capabilities, topology, memory and available resource limits. |
| Service discovery | Detected software, runtimes and listening TCP port numbers are visible. The inventory does not report the process owning each port. |
| IP addresses | The interface inventory has no address list. Peers can see the source address. Review operator input, diagnostic text, tickets and access logs separately. |
| DMI serials, machine UUIDs and cloud account identifiers | No dedicated inventory probes for these identifiers. |
| Credentials, site content and database records | The inventory has no request for application data or credentials. Other commands read selected configuration, environment variables and secrets as needed. Keep credentials and logs separate from evidence. |
| Workload context and free text | Visible in the relevant artifacts. Review paths, version strings, file and device names, application errors and annotations manually. |

The redaction scope is thread-local. Explicit exposure and a Reveal scope
are available to local inventory consumers. Arbitrary strings and nested
workload data have no automatic privacy classification.

### Container diagnostics

The local engine can report private paths, command lines and service
messages. The agent no longer requests container logs for failed readiness
checks. For failed launches and commands it reports the operation and
exit status. It accepts only the expected response shapes for engine
and service versions, settings and WordPress import receipts. A malformed
response cannot become a version or a configuration fact by default.

If a service exits during readiness, the agent can report the terminal
state, exit code and elapsed time. A separate, successful inspection
with an unambiguous true `OOMKilled` flag can add a memory warning.
Exit 137 alone cannot establish the cause. WordPress prefixes startup
errors with a fixed step so the database, web and WP-CLI failures can
be distinguished without a service log.

Older recordings may include excerpts in a signed module failure. The
reader recognises the error formats used for failed engine queries,
launches, readiness and WordPress import checks. For those recordings
it withholds raw JSON export, recorded SSE and private upload. Offline
verification still uses the original files. The dashboard replaces the
message in its summary. No original bytes change. An older client might
send data before a new history service rejects it, so upgrade the client
before using private upload.

This check covers known message formats. It cannot identify arbitrary
secrets in historical settings, custom modules, version suffixes or free
text. Review the files locally before sharing any result. See the
[service failure experiment](experiments/2026-12-30-container-diagnostics.md)
for the checks on new and historical recordings.

### Historical files

All six [August 2026 originals](../corpus/2026-08/README.md) contain
mount data outside the current public representation. This identifies a
disclosure risk without implying that each contains credentials. Older
mount tables can include account names, paths or option values. Two of
the files also contain the hardware address of a network adapter, as part
of its interface name. Agents up to 0.3.0-rc.1 signed such names. Local
verification and digest reconstruction use their historical representation.
The agent withholds raw export through the report command and bundle API
and refuses private upload of any file with either kind of data. Redacted
presentations change the visible fields. Keep the original privately for
verification.

### Required review before publication

Keep new runs, reports and event logs outside the repository. Use synthetic
fixtures for new tests. Before pushing, stage the intended changes, inspect
the staged files locally and run the same offline checks as CI.

```bash
python3 -I scripts/test-corpus.py
python3 -I scripts/check-corpus.py
```

The [guard](../scripts/check-corpus.py) pins the six originals and their
README by path and SHA-256 as of `d74de04`. It checks the working tree and
Git index under `corpus/`. Elsewhere it checks staged artifact names and
looks for the set of field names emitted by the signed bundle writer.
Renamed archives, encoded data, excerpts, arbitrary text and older commits
can escape detection. CI runs after a push, when disclosure may already have
occurred. Never attach rejected files to a public issue or CI log.

Before another release or redistribution, the maintainer must record a
private review of the legacy files, including permission for continued
publication, exposure through identifiers and free text, and the decision
to retain or withdraw each file. A matching digest establishes continuity
of bytes only. Review changes to the guard and workflow separately.

To withdraw a file, replace affected regression inputs with synthetic
fixtures first. Search for `corpus/2026-08` and the filename across the
workspace, including Rust compile-time includes. Remove the original and
its entry in `PINNED` together. Update the archive documentation and its
digest after review, or remove the directory and leave `PINNED` empty for
full retirement. Update links and rerun the checks and workspace tests.
Never repin a changed result. Deleting a file from the current tree leaves
copies in history, forks, caches and existing releases. Coordinate any
further removal privately through the [security process](../SECURITY.md).

## Cloud metadata

Inventory discovery infers the cloud platform from DMI strings. It does
not query instance metadata services for platform or account information.

## Linkability

A run ID contains a `run_` prefix and 128 random bits. The ID alone is
independent of the host. Signed bundles also contain a stable public key
and key ID. Runs signed by the same installation can be linked.

The printable score sheet omits the run ID, inventory, paths, timestamps,
warning text and keys. It retains performance data, workload, duration,
warning counts and the complete bundle digest. Anyone with a matching
recording can link the two. The dashboard's sheet URL includes the run ID
and digest. Disable browser print headers and footers and inspect the
resulting PDF, including its metadata, before sharing it.

The SHA-256 `environment_digest` groups performance-relevant facts including
device names and models, CPU topology and flags, available affinity and
budget data, total memory, kernel, virtualization, root filesystem and the
primary link speed hint. It excludes the hostname and MAC addresses. Similar
hosts can share a digest. Changes to resource limits can change it on one
host. Do not use it as proof of machine identity or as a privacy boundary.

## Revealing

```bash
darcbench inspect --include-sensitive      # local operator, explicit
```

The API honours `?include_sensitive=true` only with a loopback listener
and a valid bearer header. An SSH tunnel or reverse proxy to that
listener can carry such a request. Protect both the credential and the
forwarding endpoint. A non-loopback listener always redacts these fields.

## Standalone mode

The agent has no automatic upload of results, analytics, crash reports or
update checks. A normal Quick or Standard Local run avoids external
measurement traffic. Choosing other modules or a separate load generator
changes the destinations. Runtime preparation, installing packages and
fetching container images can generate independent traffic.

Standard and Deep select `network.transfer`. Its
[compiled endpoint list](../crates/darcbench-modules/src/network_endpoints.rs)
contains MySygnal and Speeed. A peer can see the client address, connection
times, request path and a User-Agent with the module version. DNS lookups
are visible to the configured resolver. The requests carry no inventory,
result bundle, agent identity or run ID. The 512 MiB allowance applies to
HTTP response data as described in the
[network methodology](BENCHMARK-METHODOLOGY.md#network). Transport overhead
and other traffic can increase provider billing.

External web measurement connects the chosen origin and load generator.
The ticket contains connection information and authorizes traffic. Treat
it as a short-lived secret. Each peer can observe connection metadata.

## Private history

[Private history](../apps/control-plane/PRIVATE.md) is opt-in per file.
The agent first checks that the input survives parsing without losing
fields, verifies the signature and checks the installation key. It sends
a compact redacted representation over a local Unix socket. The service
retains the submitted evidence, operator-provided labels, public keys,
credential hashes, job results and an audit of committed changes. Uploading
a bundle does not create a public page. A team owner can delete a completed
run and its job history. Audit records and existing backup or export copies
remain subject to their own retention policies. An offline export can disclose
results and identifiers to anyone with access to the file.

Public sharing, account deletion rules and any later use of aggregate
results require a published policy and operator controls before launch.

## Verified in tests

- `redaction_is_the_default`
- `reveal_is_opt_in_and_scoped`
- `debug_output_is_also_redacted`
- `names_that_repeat_a_hardware_address_are_redacted_consistently`
- `a_new_signature_never_covers_an_interface_name_with_a_hardware_address`
- `nested_policy_restores_the_outer_value`
- `hostname_is_not_serialised_by_default`
- `mac_addresses_are_redacted_by_default`
- `performance_digest_ignores_volatile_and_identifying_values`
- `mount_collection_discards_private_fields_before_storing_anything`
- `legacy_mounts_are_private_by_default_even_in_debug_and_reveal`
- `historical_mounts_reconstruct_original_signed_bytes_only_for_local_verification`
- `rejects_fields_lost_before_signature_verification`
