# Cross-OS characterisation runbook

How to measure what the same machine does under two operating systems, and what
to conclude from the difference.

This is the first step of client-line calibration, not calibration itself. It
produces raw measurements and a residual. It produces no score.

**Why it exists:** [ADR-0016](adr/0016-client-reference-darc-ref-c1.md) commits
to disclosing the cross-OS delta rather than correcting it. That commitment was
unmeasurable when it was written — `darcbench-agent` is the server line and is
Linux-only, and `darcbench-core` is a library with no entry point.
`darcbench-characterise` is the instrument that closes the gap.

---

## 0. What you need, and what will not do

**One physical machine, booted natively into each operating system.** For
DARC-REF-C1 that is the Ryzen 9 9900X / RTX 5080 host.

**A VM will not do. WSL2 will not do.** Both virtualise the thing being
measured, so the delta you get is the hypervisor's, not the operating system's.
Two drives, or a dual boot, or one drive swapped — anything where the silicon is
identical and the kernel is not.

**Use an idle, dedicated machine.** Close interactive applications and avoid
overlap with indexing, scheduled maintenance and scans. Keep security and
thermal protections enabled. Record unrelated load and predefine stop rules.
This binary lacks the server agent's continuous thermal and load guards.
On Linux, check the corresponding agent preflight first. Stop on a refusal.

**Same power and thermal conditions.** Mains power, same ambient temperature,
same case fans. Laptop on battery is a different machine.

---

## 1. Build

On each operating system, from a clean checkout of the same commit:

```bash
cargo build --locked --release -p darcbench-characterise
```

`rust-toolchain.toml` pins the compiler, so `rustup` installs and selects the
same version on both. That pin is load-bearing here: two rustc versions produce
different code, and a delta measured across two compilers measures the
compilers.

**Release only.** A debug build runs several times slower and is not comparable
to anything — the same rule as comparability rule 5 in
[SCORING-SYSTEM](SCORING-SYSTEM.md).

Record `rustc --version` on both. They must match.

---

## 2. Run

```bash
./target/release/darcbench-characterise --label linux --profile deep --passes 5 \
  > linux.csv 2> linux.ndjson
```

and, after rebooting into the other system:

```bash
./target/release/darcbench-characterise --label windows --profile deep --passes 5 \
  > windows.csv 2> windows.ndjson
```

**Leave the machine alone while it runs.** Do not use it, do not let it sleep.

`--passes 5` runs the whole suite five times in succession. Each pass
recalibrates, warms up and schedules the workers again. A single pass with
more observations cannot capture this source of variability.

For cooldown between passes use separate `--passes 1` invocations with unique
labels and files. Record their order and a consistent thermal recovery rule.
If the machine runs hot, allow at least ten minutes between invocations and
check the starting conditions again. The binary does not enforce cooldown.

---

## 3. What you have

`*.csv` — one row per repetition:

```
label,target,os,arch,profile,pass,module,module_version,metric,unit,direction,rep,warmup,value,duration_ms
```

The NDJSON provenance file records module attempts and their context,
including work calibration, worker count, ISA eligibility and warning
messages where available. CPU feature detection alone cannot prove the
instructions executed by the compiler or library. A failed diagnostic
may have partial context and no complete CSV output. Inspect both files
and the exit code before comparison.

---

## 4. Analysis

Keep all files and exit statuses. Exclude warm-ups only from the estimate.
Check the module versions, profile, thread counts, ISA eligibility, working sets,
calibration traces and warning messages before grouping. Split changed
conditions. Record failed attempts separately with their stopping times.
Include every successful pass in its original condition.

**Give each complete pass one vote.** Compute the median of measured
repetitions for each metric in each pass, then the median of those pass
medians for each OS. Identify a pass by invocation and pass number. Quick
uses 1 warm-up and 5 measured repetitions. Standard uses 2 and 7 or 14.
Deep uses 3 and 11 or 22. Pooling rows across passes gives double weight to
passes that triggered an extension. As a check, take three Deep passes of
eleven 100s and two extended passes each comprising two copies of
`[140,150,160,170,180,200,220,230,240,250,260]`. The pooled median is 150.
The five pass medians are 100, 100, 100, 200 and 200. Their median is 100.

**Show uncertainty.** Report the raw pass medians, their range, sample CV
and scaled relative MAD where defined. Report the number of extended and
failed passes. A small within-pass spread can coexist with a large change
between boots. For `windows_median / linux_median - 1`, disclose the direction
of each metric. A positive change in elapsed time means slower performance.
A zero denominator leaves the ratio undefined.

A ratio larger than either CV gives no statistical guarantee. Five passes
in one boot share a machine state. For inference, specify a practical effect
threshold, balance boot order, replicate across independent boot pairs and
hosts and report the paired effects. Preserve the boot and host grouping
when estimating uncertainty. Report single-boot comparisons descriptively.

| Metric family | Variables to investigate |
|---|---|
| `crypto_sha256`, `float_matmul` | ISA dispatch, code generation, frequency and placement |
| `compress_deflate`, `json_roundtrip`, `integer_sort` | Allocation, runtime, code generation and scheduling |
| `memory.bandwidth` | Page size, huge pages, caches, worker placement, NUMA and observation overhead |

A throughput difference alone cannot distinguish these mechanisms.

---

## 5. The allocator — a revision of ADR-0016

ADR-0016 lists the allocator as a variable to **eliminate**, by bundling one
across all targets. `darcbench-characterise` does not do that, and the reason is
a trade the ADR did not weigh.

The executable uses the platform default. Adding a bundled allocator would
introduce another build input across Windows, macOS and Linux. A controlled
second study can measure how much that changes the residual.

**Record the allocator environment.** The `target` column identifies the
target ABI. It cannot establish the runtime library version, allocator
configuration or preload overrides. Record those alongside the binary hash
and compare allocation-heavy metrics separately.

---

## 6. What to do with the result

1. **Fill in DARC-REF-C1.** The blank memory and storage rows in
   [ADR-0016](adr/0016-client-reference-darc-ref-c1.md) get the real values from
   the host, and the specification names the OS it was characterised under.
2. **Document the residual.** Keep the raw files private until the operator
   authorizes publication. Any approved report should show the measured
   differences, sampling plan and limitations without applying a correction.
3. **Add rule 7 to comparability.** OS joins the tuple in
   [SCORING-SYSTEM §6](SCORING-SYSTEM.md), displayed and never silently pooled,
   the same treatment execution scope gets under rule 6.
4. **Three hosts before `dcs/1.0.0`.** This runbook characterises one machine.
   The three-host rule in [SCORING-SYSTEM §3.1](SCORING-SYSTEM.md) still gates a
   calibrated model, and the client reference stays `calibrated: false` until it
   is satisfied.

---

## 7. Known limits of this instrument

- **The portable suite uses default machine facts.** It sizes memory from
  assumed caches on every platform. Absolute figures differ from a full
  agent run. Different placement, available parallelism, and cache or page
  behavior can also change the cross-OS delta.
- **No thermal or load guard.** The agent's watchdog is `/proc`-based and does
  not exist here. A thermally throttled or contended run looks like a slow
  operating system.
- **Two modules only.** `storage.mixed` needs `O_DIRECT` and `network.transfer`
  reaches the internet; neither belongs in a cross-OS compute comparison, and
  neither is in the portable engine.
- **This is one machine.** Results describe the observed hardware and software
  combination. Repeat on other machines before generalizing.

## 8. Bounded Linux memory diagnostics

Use the optional mode only on an admitted, dedicated test machine. Start
with one small request in a new private directory. Keep both streams and
the exit code.

```bash
umask 077
status=0
./target/release/darcbench-characterise --profile quick --label gather-01 \
  --memory-metric random_read.single --memory-working-set-mib 4 \
  --memory-min-passes 1 > gather-01.csv 2> gather-01.ndjson || status=$?
printf '%s\n' "$status" > gather-01.exit
```

This mode runs one non-cache metric and a single suite pass. The suffix
selects one or two workers. Each buffer is 1–256 MiB per worker, default
128 MiB. The plan reserves up to three buffers per worker within 25% of
effective available memory, including the Linux cgroup bound. Stacks,
allocator overhead and competing demand require additional headroom.
Admission is a point-in-time check. The cooperative limit is 60 seconds.
Never increase the limit to replace a timeout.

The selected profile still controls calibration and sampling. The floor
of 1–4 **kernel passes per repetition** is applied after calibration.
`--memory-seed` selects a decimal u64 permutation seed.
`--memory-persistent-workers` keeps the two multi-thread workers alive
from preparation through the final repetition. Disclose every difference
in these settings before comparing trials. Results carry no score.

- Exit zero gives the usual CSV and one provenance line. Inspect
  `context.diagnostic` for settings, probe timers and work counts.
- A failed diagnostic after argument parsing emits a single NDJSON record
  with `status = failed`, an error and the request settings. The CSV has
  only its header. If measurement started, inspect
  `context.diagnostic.completed_samples` and `probes`. Missing calibration
  leaves both calibrated and effective pass counts null. A refusal before
  allocation may have no timers at all. Keep these as censored attempts,
  outside the completed-trial aggregate.
- Syntax errors and operating system failures such as a killed process or
  unwritable output may leave plain text or no record. Preserve the exit
  status independently. Do not reconstruct a missing observation.

### Check sensitivity to the cache probe size

Use an idle, isolated Linux test host. Read the recorded **Memory working
sets** table first. Choose a small size, the measured probe size and a
larger size. Keep the worker count fixed. For a second comparison, change
only that count. Each invocation runs a single scan series. For example,
these commands test 512 KiB per worker with eight workers.

```sh
scripts/build-static.sh --characterise --target x86_64-unknown-linux-musl
target/x86_64-unknown-linux-musl/release/darcbench-characterise \
  --profile quick --label scan-01 --cache-read-kib 512 --cache-workers 8 \
  > scan-01.csv 2> scan-01.ndjson
printf '%s\n' "$?" > scan-01.exit
```

The tool also builds for `aarch64-unknown-linux-musl`. Keep its SHA-256
with the results. Release packages include only the agent. The tool accepts
32–2048 KiB in 4 KiB steps and 1–8 workers. Both options are required.
Choose a worker count within the test host's CPU allocation. The diagnostic
uses ordinary OS placement. The single worker uses the coordinator. Multiple
workers use separate teams for preparation and timing. The same memory
admission, 60-second limit and failure reporting apply. The conservative
budget allows for three buffers per worker even though a read uses one.

Check `context.diagnostic.working_set_source` for `explicit_kib` and
`working_set_bytes_per_worker` for the exact request. Each repetition
reports the aggregate MiB/s of `cache_read.single` or `cache_read.multi`.
Multiply the per-worker size by workers and `effective_passes` to reconstruct
the bytes scanned. Keep the NDJSON with the CSV. Its explicit size may
exceed L2. Any change in rate can reflect scheduling, competing threads or
other factors. The tool cannot establish cache residency, total DRAM traffic
or the right worker count for a different host. Rotate the order between
blocks and keep refusals, slow runs and incomplete attempts. Never pool
these scans with scored agent results or use them to set calibration anchors.

See the [paired observer experiment](experiments/2026-12-15-memory-observer.md)
for one limit of emulated measurements.
