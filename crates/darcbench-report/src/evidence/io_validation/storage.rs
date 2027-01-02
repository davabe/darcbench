//! Independent storage v3 and v4 checks for the plan, logical I/O, operation times
//! and order statistics. Verification never touches the benchmark fixture.

use super::*;
use darcbench_protocol::events::ModuleSampleEvent;

mod calibration;

const MIB: u64 = 1 << 20;
const BLOCK: u64 = 4096;
const COUNTS: &str = "context.io_counts";
const WRITES: Issue = ("", "context.logical_write_bytes");
const RETENTION: Issue = ("", "context.short_run_retention_ratio");
const MIXED: &str = "random_mixed_4k.qd16";
const SYNC: &str = "latency_fsync.mean";
pub(in crate::evidence) const KEYS: [&str; 8] = [
    "sequential_read.qd1",
    "sequential_write.qd1",
    "random_read_4k.qd1",
    "random_read_4k.qd16",
    "random_write_4k.qd1",
    "random_write_4k.qd16",
    MIXED,
    SYNC,
];

#[derive(Deserialize)]
struct Tail {
    p99_ms: f64,
    less: u64,
    equal: u64,
    sum_ms: f64,
    quantiles: Option<Vec<Quantile>>,
}

#[derive(Clone, Copy, Deserialize)]
struct Quantile {
    permille: u64,
    rank: u64,
    value_ms: f64,
    less: u64,
    equal: u64,
}

impl Tail {
    /// The reported points must fit *one* sorted sample. Ties at
    /// multiple ranks identify the same group. Between distinct
    /// groups every unreported value is at least one timer tick from
    /// both neighbours. Bound the sum over those disjoint intervals.
    fn consistent_quantiles(&self, n: u64, window: f64) -> bool {
        let Some(extra) = self.quantiles.as_deref() else {
            return false;
        };
        let mut extra = extra.iter().copied();
        let mut previous: Option<Quantile> = None;
        let mut low_sum = 0.0;
        let mut high_sum = 0.0;
        let mut consumed = 0;
        let mut lower = 0.0;
        // The work-plan limits were checked before iterating here.
        for level in [500, 950, 990, 999] {
            let rank = (level * n).div_ceil(1000);
            let point = if level == 990 {
                Quantile {
                    permille: 990,
                    rank,
                    value_ms: self.p99_ms,
                    less: self.less,
                    equal: self.equal,
                }
            } else if rank == n {
                continue;
            } else if let Some(point) = extra.next() {
                point
            } else {
                return false;
            };
            if point.permille != level
                || point.rank != rank
                || point.less >= rank
                || point.equal > n - point.less
                || point.less + point.equal < rank
                || !fits(point.value_ms, window)
            {
                return false;
            }
            if let Some(prev) = previous {
                if point.value_ms == prev.value_ms {
                    if point.less != prev.less || point.equal != prev.equal {
                        return false;
                    }
                    continue;
                }
            }
            if point.less < consumed || !fits(lower, point.value_ms) {
                return false;
            }
            let gap = point.less - consumed;
            if gap > 0 && !fits(lower + TICK_MS, point.value_ms) {
                return false;
            }
            let tied = point.value_ms * point.equal as f64;
            low_sum += lower * gap as f64 + tied;
            high_sum += (point.value_ms - TICK_MS) * gap as f64 + tied;
            consumed = point.less + point.equal;
            lower = point.value_ms + TICK_MS;
            previous = Some(point);
        }
        let remaining = n - consumed;
        let slack = 1.0 + 2.0 * n as f64 * f64::EPSILON;
        extra.next().is_none()
            && (remaining == 0 || fits(lower, window))
            && fits(low_sum + lower * remaining as f64, self.sum_ms * slack)
            && fits(self.sum_ms, (high_sum + window * remaining as f64) * slack)
    }
}

#[derive(Deserialize)]
struct Counts {
    synchronous_jobs: u64,
    ramp_operations: u64,
    probe_count: usize,
    probe_operations: u64,
    probe_batches: Vec<u64>,
    operations_per_repetition: u64,
    phase_operation_limit: u64,
    budget_limited: bool,
    operations_all_phases: u64,
    writes_all_phases: u64,
    measured_write_counts: Vec<u64>,
    logical_write_bytes: u64,
    p99_rank: Option<u64>,
    tail_observations: Vec<Tail>,
}

struct Shape {
    key: &'static str,
    depth: u64,
    block: u64,
    limit: u64,
    writes: bool,
    tail: Option<&'static str>,
}

impl Shape {
    fn new(key: &'static str, share: u64) -> Self {
        let depth = if key.ends_with(".qd16") { 16 } else { 1 };
        let block = if key.starts_with("sequential_") {
            MIB
        } else {
            BLOCK
        };
        let tail = match key {
            "random_read_4k.qd1" => Some("latency_read_4k.p99"),
            "random_write_4k.qd1" => Some("latency_write_4k.p99"),
            _ => None,
        };
        let quarters = match key {
            "sequential_write.qd1" => 8,
            "random_write_4k.qd16" => 6,
            MIXED => 4,
            "random_write_4k.qd1" | SYNC => 1,
            _ => 0,
        };
        let maximum = if block == MIB { 2048 } else { 1 << 17 };
        let limit = if quarters == 0 {
            maximum
        } else {
            (share * quarters / 4 / block).min(maximum) / depth * depth
        };
        Self {
            key,
            depth,
            block,
            limit,
            writes: quarters != 0,
            tail,
        }
    }

    fn writes(&self, phase: u64, attempt: usize, ops: u64) -> u64 {
        if self.key == MIXED {
            mixed_writes(phase, attempt, ops)
        } else if self.writes {
            ops
        } else {
            0
        }
    }

    fn unit(&self) -> &'static str {
        if self.key == SYNC {
            "ms"
        } else if self.block == MIB {
            "MiB/s"
        } else {
            "IOPS"
        }
    }

    // Each shape fixes the batch before the first warm-up. Even when
    // cancellation loses the counters, its rate and clock still encode
    // the same integer batch in every observation.
    fn operations(&self, sample: &ModuleSampleEvent) -> Option<u64> {
        let elapsed = sample.duration_ms;
        if !fits(TICK_MS, elapsed) || sample.value <= 0.0 {
            return None;
        }
        let work = if self.key == SYNC {
            elapsed / sample.value
        } else {
            elapsed * sample.value / 1000.0
        };
        let ops = work.round() as u64;
        ((1..=self.limit).contains(&ops)
            && ops.is_multiple_of(self.depth)
            && close_positive(work, ops as f64))
        .then_some(ops)
    }

    /// Validate all bounds before replaying the mixed sequence. In v3
    /// only the last probe can be clipped to the remaining phase budget.
    fn probe_floor_ms(&self, c: &Counts, plan: &Plan<'_>) -> Result<f64> {
        let issue = (self.key, COUNTS);
        let ops = c.operations_per_repetition;
        let ramp = self.limit.min(64);
        let v4 = plan.module.module.version == "4.0.0";
        // 3*(1 + 2 + ... + 2^15) exceeds the largest quota of 131072.
        let max_probes = if v4 { 45 } else { 25 };
        if c.synchronous_jobs != self.depth
            || c.ramp_operations != ramp
            || c.phase_operation_limit != self.limit
            || ops == 0
            || ops > self.limit
            || !ops.is_multiple_of(self.depth)
            || c.probe_batches.len() != c.probe_count
            || !(1..=max_probes).contains(&c.probe_count)
            || c.measured_write_counts.len() != plan.measured
            || c.probe_operations > self.limit
            || c.operations_all_phases != ramp + c.probe_operations + ops * plan.reps() as u64
            || c.p99_rank != self.tail.map(|_| (99 * ops).div_ceil(100))
            || c.tail_observations.len()
                != if self.tail.is_some() {
                    plan.measured
                } else {
                    0
                }
        {
            return Err(issue);
        }
        if v4 {
            let decision = calibration::replay(self, c, plan)
                .ok_or((self.key, "context.io_counts.calibration"))?;
            return Ok(decision.setup_ns as f64 / 1_000_000.0);
        }
        let mut previous = 0;
        let mut probes = 0;
        let target = plan.target_ms as f64;
        let mut minimum_ms = 0.0;
        for &batch in &c.probe_batches {
            let left = self.limit - probes;
            let (min, max) = if previous == 0 {
                (self.depth, self.depth)
            } else {
                ((previous * 2).min(left), (previous * 16).min(left))
            };
            if batch == 0 || !(min..=max).contains(&batch) || !batch.is_multiple_of(self.depth) {
                return Err(issue);
            }
            // The next request floors the scaled batch count. Unless
            // clipped by the budget or 16x growth ceiling, its size
            // bounds the preceding probe's duration from below.
            if batch < max {
                minimum_ms += target / 4.0 * previous as f64 / (batch + self.depth) as f64;
            }
            previous = batch;
            probes += batch;
        }
        if c.probe_operations != probes
            || c.budget_limited != (ops == self.limit || probes == self.limit)
            || (probes < self.limit && ops > 4 * previous)
        {
            return Err(issue);
        }
        // Only an exhausted probe budget can force the clock up to
        // target/4. Otherwise the final probe reached it on its own.
        // A forced reading selects at least four times the actual
        // last batch, subject to the repetition cap. Below both caps
        // invert the nearest-integer extrapolation, including the
        // half-batch rounding interval. A clipped probe's requested
        // size cancels against its elapsed-time scaling.
        if ops < self.limit && ops < 4 * previous {
            minimum_ms += target * previous as f64 / (ops as f64 + self.depth as f64 / 2.0);
        } else if probes < self.limit {
            minimum_ms += target / 4.0;
        }
        Ok(minimum_ms)
    }

    fn check_counts(&self, c: &Counts, plan: &Plan<'_>) -> Result<f64> {
        let minimum_ms = self.probe_floor_ms(c, plan)?;
        let issue = (self.key, COUNTS);
        let ops = c.operations_per_repetition;
        let ramp = c.ramp_operations;
        let mut writes = self.writes(0, 0, ramp);
        for (i, &batch) in c.probe_batches.iter().enumerate() {
            writes += self.writes(1, i, batch);
        }
        for i in 0..plan.reps() {
            let count = self.writes(2, i, ops);
            if i >= plan.warmups && c.measured_write_counts[i - plan.warmups] != count {
                return Err(issue);
            }
            writes += count;
        }
        if c.writes_all_phases != writes || c.logical_write_bytes != writes * self.block {
            return Err(issue);
        }
        Ok(minimum_ms)
    }
    fn check_samples(&self, c: &Counts, plan: &Plan<'_>) -> Result<f64> {
        let m = plan.module;
        let metric = m.metric(self.key).ok_or((self.key, "samples"))?;
        let ops = c.operations_per_repetition;
        let sync = self.key == SYNC;
        let direction = if sync {
            Direction::LowerIsBetter
        } else {
            Direction::HigherIsBetter
        };
        if metric.samples.len() != plan.reps() {
            return Err((self.key, "samples"));
        }
        let mut observed = Vec::new();
        let mut series = Vec::new();
        let mut tails = Vec::new();
        let mut elapsed = 0.0;
        for (i, sample) in metric.samples.iter().enumerate() {
            let duration_ms = sample.duration_ms;
            let (rep, warmup) = plan.phase(i);
            // Duration's smallest positive observation is one nanosecond.
            // Allow binary64 rounding during conversion to milliseconds.
            if !fits(TICK_MS, duration_ms)
                || (!warmup
                    && duration_ms < 20.0
                    && !warned(m, Some(self.key), WarningCode::ValidationFailed))
            {
                return Err((self.key, "samples"));
            }
            elapsed += duration_ms;
            // A sequential operation transfers exactly one MiB.
            let value = if sync {
                duration_ms / ops as f64
            } else {
                1000.0 * ops as f64 / duration_ms
            };
            series.push(MetricSample {
                rep,
                warmup,
                duration_ms,
                value,
            });
            if warmup {
                continue;
            }
            observed.push(sample.value);
            if let Some(key) = self.tail {
                let t = &c.tail_observations[rep as usize];
                if !fits(t.sum_ms, duration_ms)
                    || (matches!(
                        m.module.version.as_str(),
                        "3.1.0" | "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0"
                    ) && !t.consistent_quantiles(ops, duration_ms))
                    || !plausible_tail(ops, t.p99_ms, t.less, t.equal, t.sum_ms, duration_ms)
                {
                    return Err((key, COUNTS));
                }
                tails.push(MetricSample {
                    rep,
                    warmup,
                    duration_ms,
                    value: t.p99_ms,
                });
            }
        }
        plan.series(self.key, self.unit(), direction, false, &series, true)?;
        if let Some(key) = self.tail {
            plan.series(
                key,
                "ms",
                Direction::LowerIsBetter,
                true,
                &tails,
                ops >= 100
                    && (!matches!(
                        m.module.version.as_str(),
                        "3.1.1" | "3.1.2" | "3.1.3" | "4.0.0"
                    ) || tails.iter().all(|p| p.value > 0.0)),
            )?;
        }
        if self.writes {
            let third = observed.len() / 3;
            let first = summarize(&observed[..third]).ok_or(RETENTION)?.median;
            let last = summarize(&observed[observed.len() - third..])
                .ok_or(RETENTION)?
                .median;
            let ratio = if sync { first / last } else { last / first };
            let found = m
                .context
                .get("short_run_retention_ratio")
                .and_then(|v| v.get(self.key))
                .and_then(Value::as_f64)
                .ok_or(RETENTION)?;
            if !close_positive(found, ratio)
                || (ratio < 0.70 && !warned(m, Some(self.key), WarningCode::ValidationFailed))
            {
                return Err(RETENTION);
            }
        }
        Ok(elapsed)
    }
}

/// A failed attempt can end at any repetition, including the last.
/// Derived latency statistics are never a second invocation.
pub(in crate::evidence) fn matches_prefix(
    samples: &[ModuleSampleEvent],
    profile: Profile,
    version: &str,
) -> bool {
    let (warmups, measured, target_ms) = crate::evidence::schedule(profile);
    let share = crate::evidence::storage_share(target_ms);
    samples
        .chunks(warmups + measured)
        .enumerate()
        .all(|(index, series)| {
            let Some(&key) = KEYS.get(index) else {
                return false;
            };
            let shape = Shape::new(key, share);
            let Some(ops) = shape.operations(&series[0]) else {
                return false;
            };
            // An unreported trace can still rule out sizes which cannot
            // occur on either side of the slow-device guard.
            if version == "4.0.0" && shape.tail.is_some() && (26..100).contains(&ops) {
                return false;
            }
            series.iter().enumerate().all(|(rep, s)| {
                s.metric_key == key
                    && s.unit == shape.unit()
                    && s.rep as usize == rep
                    && s.warmup == (rep < warmups)
                    && shape.operations(s) == Some(ops)
            })
        })
}

/// SplitMix64 output from a known counter value. Each worker consumes
/// 512 words to initialize a 4 KiB buffer, then two words per operation
/// (offset and write decision). The seventh shape has stream tag six.
fn mixed_writes(phase: u64, attempt: usize, ops: u64) -> u64 {
    const STEP: u64 = 0x9E37_79B9_7F4A_7C15;
    fn mix(mut word: u64) -> u64 {
        word = (word ^ (word >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        word ^ (word >> 31)
    }
    let mut writes = 0;
    for worker in 0..16 {
        let tag = (6 << 56) | (phase << 48) | ((attempt as u64) << 8) | worker;
        let seed = mix((0x0DA2_C8E0_C4A1_5EED ^ tag).wrapping_add(STEP));
        let mut state = seed.wrapping_add(STEP.wrapping_mul(512));
        for _ in 0..ops / 16 {
            state = state.wrapping_add(STEP.wrapping_mul(2));
            writes += u64::from(mix(state) % 100 >= 70);
        }
    }
    writes
}

/// Explain only searches which can be reconstructed. The report also
/// serves old records, where a probe count cannot recover missing clocks.
pub(crate) fn storage_calibration(
    module: &ModuleResult,
    profile: Profile,
) -> Vec<crate::StorageCalibration> {
    if module.module.id.as_str() != "storage.mixed" || module.module.version != "4.0.0" {
        return Vec::new();
    }
    let (warmups, measured, target_ms) = crate::evidence::schedule(profile);
    let plan = Plan {
        module,
        warmups,
        measured,
        target_ms,
    };
    let share = crate::evidence::storage_share(target_ms);
    KEYS.iter()
        .filter_map(|key| {
            let raw = module.context.get("io_counts")?.get(key)?;
            calibration::replay(
                &Shape::new(key, share),
                &Counts::deserialize(raw).ok()?,
                &plan,
            )
        })
        .collect()
}

/// Charge setup before the first emitted sample without running the
/// mixed write-count reconstruction a second time.
pub(in crate::evidence) fn calibration_floor_ms(
    module: &ModuleResult,
    key: &str,
    workload: Profile,
) -> Option<f64> {
    let shape_key = KEYS.iter().copied().find(|&k| k == key)?;
    let (warmups, measured, target_ms) = crate::evidence::schedule(workload);
    let plan = Plan {
        module,
        warmups,
        measured,
        target_ms,
    };
    let counts = Counts::deserialize(module.context.get("io_counts")?.get(key)?).ok()?;
    Shape::new(shape_key, crate::evidence::storage_share(target_ms))
        .probe_floor_ms(&counts, &plan)
        .ok()
}

pub(in crate::evidence) fn scratch_mount(
    module: &darcbench_protocol::ModuleResult,
) -> Result<Option<darcbench_inventory::storage::target::ScratchMount>> {
    use darcbench_inventory::storage::target::ScratchMount;

    if !matches!(module.module.version.as_str(), "3.1.2" | "3.1.3" | "4.0.0") {
        return Ok(None);
    }
    let invalid = ("", "context.scratch_mount");
    let raw = module.context.get("scratch_mount").ok_or(invalid)?;
    let fs = module
        .context
        .get("filesystem")
        .and_then(Value::as_str)
        .ok_or(invalid)?;
    if raw.is_null() {
        return matches!(fs, "unknown" | "tmpfs" | "ramfs" | "hugetlbfs")
            .then_some(None)
            .ok_or(invalid);
    }
    let mount = ScratchMount::deserialize(raw).map_err(|_| invalid)?;
    if let Some(capacity) = mount.extent_bytes() {
        let fixture = module
            .context
            .get("plan")
            .and_then(|plan| plan.get("fixture_bytes"))
            .and_then(Value::as_u64)
            .ok_or(BAD_PLAN)?;
        // Available space cannot exceed the size of a bound extent. This
        // is necessary, and does not establish actual free space at setup.
        if fixture > capacity / 8 || fixture > capacity.saturating_sub(2048 * MIB) {
            return Err(invalid);
        }
    }
    // Explicit nulls distinguish a probe without a device from a malformed
    // producer that failed to record the field at all.
    if mount.filesystem != fs
        || (mount.is_mirror() && !matches!(module.module.version.as_str(), "3.1.3" | "4.0.0"))
        || !mount.is_canonical()
        || serde_json::to_value(&mount).as_ref().ok() != Some(raw)
    {
        return Err(invalid);
    }
    Ok(Some(mount))
}

pub(super) fn check(plan: &Plan<'_>) -> Result<f64> {
    let m = plan.module;
    scratch_mount(m)?;
    let ctx = &m.context;
    let p = ctx.get("plan").ok_or(BAD_PLAN)?;
    if m.module.version == "4.0.0"
        && p.get("calibration_policy").and_then(Value::as_str) != Some("median_of_three_v1")
    {
        return Err(BAD_PLAN);
    }
    let fixture = p
        .get("fixture_bytes")
        .and_then(Value::as_u64)
        .ok_or(BAD_PLAN)?;
    let direct = p
        .get("direct_io")
        .and_then(Value::as_bool)
        .ok_or(BAD_PLAN)?;
    // Frozen public labels from the storage v3 mountinfo and
    // fstatfs probes. Never treat a private subtype as a fact.
    let fs = ctx
        .get("filesystem")
        .and_then(Value::as_str)
        .filter(|s| {
            matches!(
                *s,
                "ext2"
                    | "ext3"
                    | "ext4"
                    | "xfs"
                    | "btrfs"
                    | "zfs"
                    | "overlay"
                    | "vfat"
                    | "exfat"
                    | "ntfs"
                    | "ntfs3"
                    | "f2fs"
                    | "fuseblk"
                    | "bcachefs"
                    | "jfs"
                    | "reiserfs"
                    | "nfs"
                    | "nfs4"
                    | "cifs"
                    | "smb3"
                    | "ceph"
                    | "9p"
                    | "tmpfs"
                    | "ramfs"
                    | "hugetlbfs"
                    | "unknown"
            )
        })
        .ok_or(BAD_PLAN)?;
    if !crate::evidence::valid_storage_fixture(fixture)
        || p.get("constrained_by_free_space").and_then(Value::as_bool) != Some(fixture < 2048 * MIB)
        || ((!direct || matches!(fs, "tmpfs" | "ramfs" | "hugetlbfs" | "unknown"))
            && !warned(m, None, WarningCode::ValidationFailed))
    {
        return Err(BAD_PLAN);
    }
    for (key, value) in [
        ("small_block_bytes", BLOCK),
        ("large_block_bytes", MIB),
        ("deep_queue_depth", 16),
        ("mixed_read_share_pct", 70),
        ("minimum_tail_operations", 100),
        ("target_rep_ms", plan.target_ms),
        ("warmup_reps", plan.warmups as u64),
        ("measured_reps", plan.measured as u64),
    ] {
        if p.get(key).and_then(Value::as_u64) != Some(value) {
            return Err(BAD_PLAN);
        }
    }
    for (key, value) in [
        ("queue_model", "synchronous_workers"),
        ("offset_policy", "interleaved_stripes_with_replacement"),
        ("durability_operation", "random_write_4k_then_fdatasync"),
        ("tail_statistic", "median_of_repetition_nearest_rank_p99"),
    ] {
        if p.get(key).and_then(Value::as_str) != Some(value) {
            return Err(BAD_PLAN);
        }
    }
    let map = |key: &str, len| {
        ctx.get(key)
            .and_then(Value::as_object)
            .filter(|v| v.len() == len)
    };
    let counts = map("io_counts", 8).ok_or(("", COUNTS))?;
    let calibration = map("calibration", 8).ok_or(("", "context.calibration"))?;
    map("short_run_retention_ratio", 5).ok_or(RETENTION)?;
    if m.metrics.iter().any(|metric| {
        !KEYS.contains(&metric.key.as_str())
            && !matches!(
                metric.key.as_str(),
                "latency_read_4k.p99" | "latency_write_4k.p99"
            )
    }) {
        return Err(("", "metrics"));
    }

    let share = crate::evidence::storage_share(plan.target_ms);
    let limit = fixture + crate::evidence::storage_phase_bytes(plan.target_ms, plan.reps());
    let mut spent = fixture;
    let mut elapsed = 0.0;
    for key in KEYS {
        let shape = Shape::new(key, share);
        let c = counts
            .get(key)
            .and_then(|v| Counts::deserialize(v).ok())
            .ok_or((key, COUNTS))?;
        if calibration
            .get(&format!("{key}.operations"))
            .and_then(Value::as_u64)
            != Some(c.operations_per_repetition)
        {
            return Err((key, "context.calibration"));
        }
        elapsed += shape.check_counts(&c, plan)?;
        elapsed += shape.check_samples(&c, plan)?;
        spent += c.logical_write_bytes;
    }
    if ctx.get("logical_write_limit_bytes").and_then(Value::as_u64) != Some(limit)
        || ctx.get("logical_write_bytes").and_then(Value::as_u64) != Some(spent)
        || spent > limit
    {
        return Err(WRITES);
    }
    Ok(elapsed)
}
