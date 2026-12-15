# Field corpus, August 2026

Six signed bundles from three hosts. They cover the Quick and Deep
sections of [Field evidence](../../docs/FIELD-EVIDENCE.md). Later
development runs discussed there are outside this archive.

```bash
for b in corpus/2026-08/*.json; do darcbench verify "$b"; done
```

All six signatures and source score cards verify. The independent validator
reports Partial for each under its own version. The files are published
**byte for byte as the agent wrote them**, and
`.gitattributes` marks this directory `-text` so a checkout on any platform is
the same file that was signed.

The signature covers a canonical representation. A CRLF checkout can still
verify. The current reader also checks that the input loses no fields during
parsing. Keep the original bytes to preserve provenance.

## What is here

| File | Host | Profile | Notes |
|---|---|---|---|
| `run_50437d01…` | H1 — Xeon E-2274G, 4c/8t | `quick` | |
| `run_80a1e5d0…` | H2 — Xeon E5-1620 v2, 4c/8t | `quick` | `schedutil`, load1 1.46 |
| `run_f63fb2c0…` | H3 — 2 × Xeon E5-2699 v3, 36c/72t | `quick` | 2 NUMA nodes |
| `run_90e392e0…` | H1 — Xeon E-2274G, 4c/8t | `deep` | |
| `run_74bbe75a…` | H2 — Xeon E5-1620 v2, 4c/8t | `deep` | |
| `run_091150b5…` | H3 — 2 × Xeon E5-2699 v3, 36c/72t | `deep` | |

The `quick` runs were made as root, the `deep` runs as an ordinary user. All six
came from one static musl binary,
`sha256:2e8308c5717b1f2ec8093318ecf9704574d2f5d88ad5a150e921aeb74e0e248a`, so
`build_target` and `agent_build_hash` match across all of them.

**Use this set for regression checks.** It informed decisions about
methodology and metric inclusion. The provisional references still need
physical calibration. In H2 Deep, all 11 parallel download repetitions
exceeded the recorded interface speed. See the
[offline timing analysis](../../docs/FIELD-EVIDENCE.md#rechecking-the-archived-downloads)
before interpreting historical rates.

## Privacy

These are public historical files. Review the
[current privacy guidance](../../docs/PRIVACY.md) before sharing them
elsewhere. All six contain mount data outside the current public
representation. This is a finding about the scope of the fields. It
does not demonstrate that a particular credential was included.

One `node.runtime` precondition failure in `run_74bbe75a…` includes a path
under a user home directory. New runtime diagnostics use
`runtime_exec::elide_home` for this path. Other free text still needs
review. The original remains unchanged so its signature can be checked.

The hostname and interface MAC fields are redacted. Hardware and software
details, listening ports, timestamps and the installation public key remain
visible. A shared public key can link runs. Current agents can verify these
legacy originals locally and display redacted summaries. The raw bundle
export and upload paths refuse their historical mount representation.
