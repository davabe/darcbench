# Metric contracts and coverage, 15 December 2026

An unchanged score can conceal a change in the meaning of an observation.
For example, a rate of 100 Mbit/s relabelled as 100 MiB/s retains its numeric
value. A calculated cache speedup can also disagree with both build times
while each individual summary remains internally consistent. A missing
measurement may be a real failed phase. The verifier needs evidence about
the phase before accepting the omission.

## What was checked

The registry test compares all registered producers with the JSON catalogue.
It reads metric keys, units and directions from execution definitions,
including both CPU shapes, the single memory latency shape and the storage
tails. It rejects duplicate or unused declarations. A separate report test
compares the same catalogue with versioned validation rules. The production
verifier uses fixed Rust rules for each known version. Updating a manifest
alone cannot reinterpret a signed record.

| Module | Version | Keys | Additional checks |
| --- | --- | ---: | --- |
| cpu.mixed | 1.1.1 | 10 | Work per iteration and repetition plan |
| memory.bandwidth | 3.0.0 | 13 | Buffer shapes, stream counts and repetition plan |
| storage.mixed | 3.0.0 | 10 | Operation counts, writes and latency ranks |
| network.transfer | 3.0.0 | 7 | Attempts, transfer arithmetic and derived jitter |
| web.static | 2.0.0 | 7 | Success counts, elapsed time and latency ranks |
| php.runtime | 1.0.1 | 7 | Fixed calibrated work per series and startup batches |
| node.runtime | 1.0.1 | 7 | Fixed calibrated work per series and startup batches |
| database.oltp | 1.0.1 | 6 | Phase summaries and relationship of estimated p95 to mean |
| database.cache | 1.0.1 | 6 | Phase summaries and paired unloaded mean and maximum |
| wordpress.site | 1.0.1 | 5 | Cold observation, capacity and up to nine responses per path |
| deployment.container | 1.0.1 | 7 | Paired builds, speedup, transfers and startup series |

The 85 keys represent possible output. On a completed module every expected
phase must be accounted for. For example, a failed read latency phase can
withhold its estimated p95 too. A degraded result must identify the affected
phase with a validation warning. An unrelated high variance warning cannot
explain the omission. The network, local HTTP and storage verifiers use their
own recorded attempts and workload-specific criteria.

Two silent losses were found in the producers. A failed image transfer could
remove the save or load rate without warning. The deployment module now names
each missing rate. Successful majorities could also hide failed WordPress
requests or container starts. A partial series now carries a warning. Those
series retain their successful observations in order. They still lack the
positions and durations of failed attempts. PHP and Node retain zero markers
for failed attempts and compute their summaries from positive measured values.
The verifier recovers a common integer operation count from rate times elapsed
seconds. Successful process starts report the batch duration divided by eight.

## Run and historical coverage

The verifier requires the declared event protocol and bundle schema. Every
completed pass must contain each planned module once with the planned version.
A failed or skipped module occupies its own slot. An interruption may leave
the final pass incomplete. The verifier checks cycle numbers and telemetry
coverage separately. Legacy custom profiles can lack the original workload
profile.

The four coverage counters in `EvidenceCounts` count module results per cycle.
`contract_checked_modules` and `unknown_contract_modules` cover completed
and degraded results. `incomplete_modules` covers failed and cancelled
attempts. `unattempted_modules` includes explicit skips and the remaining
slots in an interrupted pass. Only complete contract coverage can satisfy
the server's validation gate. All other eligibility and calibration rules
remain in effect.

The six signed August records retain their original signatures, recomputed
scores and verdicts. Each row describes a single record in that group.

| Profile | Records | Sampled metrics | Summary only | Checked | Unknown | Incomplete | Unattempted |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Quick | 3 | 31 | 2 | 0 | 3 | 0 | 0 |
| Deep | 3 | 40 | 7 | 0 | 5 | 6 | 0 |

Earlier versions still receive the applicable general and historical checks.
Unknown coverage means a complete version-specific contract could not be
verified. An otherwise consistent future version can still be inspected.
A signature authenticates the submitted evidence. Neither signatures nor
arithmetic checks establish that an external service actually performed the
claimed work. In particular, the OLTP standard deviation is absent from the
structured summary, so only a necessary bound on the estimated p95 can be
checked.

## Reproduction

Run the following filtered tests from the workspace root with dependencies
already cached. The network tests use a deterministic transport double. No
live benchmark, service or public endpoint is needed.

```sh
export CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true RUST_TEST_THREADS=2
cargo test --offline --locked --jobs 2 -p darcbench-modules --lib --quiet -- \
  registry::tests::documented_metrics registry::tests::documented_repetition \
  deployment_container::tests::missing_transfer deployment_container::tests::a_rate_is_not \
  wordpress_site::tests::partial_response_series metric_keys_are_unique web_static::tests::latency_tail_preserves \
  network_transfer::tests::offline_verification_reconstructs_simulated_paths_and_download_groups \
  network_transfer::tests::unchanged_summaries_cannot_hide_altered_network_evidence \
  network_transfer::tests::simulated_network_rejects_wrong_units_missing_and_unexpected_metrics
cargo test --offline --locked --jobs 2 -p darcbench-report --lib --quiet -- \
  evidence::io_tests evidence::tests evidence::contract_tests \
  reliability::tests::all_historical validate::tests::
```

The mutation tests change one key, unit, direction, tail flag, dispersion
flag, omission or duplication at a time. All 595 mutations of complete
fixtures were rejected. This exercises the declared contracts using stored
or synthetic evidence. It does not establish runtime availability, benchmark
accuracy or calibration on any host.
