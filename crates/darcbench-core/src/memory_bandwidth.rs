//! `memory.bandwidth` - the Phase 2 memory module.
//!
//! # What it measures
//!
//! Seven access patterns, each in a single-threaded and a multi-threaded shape
//! except for latency:
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `sequential_read` | MiB/s | Scans: log processing, full-table reads, template rendering |
//! | `sequential_write` | MiB/s | Buffer fills, response assembly, page-cache population |
//! | `sequential_copy` | MiB/s | `memcpy` between buffers, which is most of what a web server does with bytes |
//! | `triad` | MiB/s | Multi-stream traffic; the pattern that actually saturates a memory controller |
//! | `random_read` | MiB/s | Hash lookups, index probes, interpreter object graphs |
//! | `cache_read` | MiB/s | The same scan when the working set fits in cache |
//! | `latency_random` | ns | Pointer chasing: linked structures, B-tree descent, PHP arrays |
//!
//! Reporting `cache_read` next to `sequential_read` is the point of including
//! it: the ratio between them is the cliff a workload falls off when its
//! working set stops fitting in cache, and it varies enormously between a
//! machine with 96 MiB of L3 and a shared instance with 4 MiB.
//!
//! # The trap this module exists to avoid
//!
//! `docs/BENCHMARK-METHODOLOGY.md`: *"measuring the page cache and calling it
//! memory bandwidth. Working sets must exceed last-level cache by a documented
//! multiple, buffers must be touched before timing, and the cache topology
//! captured in inventory is used to size them."*
//!
//! So, concretely:
//!
//! * Target [`LLC_MULTIPLE`] times one reported last-level cache for a
//!   single worker or for the aggregate of a team, subject to the budget.
//!   Multiple caches can hold more. The agent checks the allowed cache
//!   domains separately without resizing the v3 kernels. See [`Plan`].
//! * Every buffer is written once before any timing, so page faults, zero-page
//!   sharing and NUMA first-touch placement are paid for outside the
//!   measurement.
//! * Buffers are allocated once per shape and reused across repetitions, so
//!   allocation never lands inside a timed region.
//! * When the host reports no cache topology, the module falls back to a
//!   documented default **and says so** in its context and warnings, rather
//!   than quietly measuring cache.
//!
//! # Safety
//!
//! The module writes nothing, opens no socket and spawns no process, but it
//! does allocate. DARCBench is designed to run on machines that are already
//! serving customers, and pushing a live host into swap to measure its memory
//! bandwidth would be an outage that also produces a number describing the swap
//! device. The working buffers are capped at [`MEMORY_BUDGET_FRACTION`] of
//! available memory when known. Thread stacks and allocator overhead are extra.
//! A fixed conservative cap applies if available memory is unknown.

use std::hint::black_box;
use std::time::{Duration, Instant};

use darcbench_protocol::metrics::{Direction, Metric, MetricSample, Warning, WarningCode};
use darcbench_protocol::stats::{metric_outlier_indices, summarize};
use darcbench_protocol::ModuleId;

use crate::harness::{completed_sample, try_calibrate_confirmed, Repetitions};
use crate::module::{
    BenchmarkModule, MachineFacts, ModuleError, ModuleManifest, ModuleOutput, ModuleParams,
    ModuleReporter, RepetitionPolicy, SafetyClass,
};
use crate::workloads::{SplitMix64, CORPUS_SEED};

/// Workload-definition version. Major bump = results are not comparable.
/// Version 2 distributes multi-thread first-touch preparation across workers
/// and constrains sizing by effective cgroup memory. Version 2.0.1 keeps a
/// single-thread working set on the coordinator that will measure it.
/// Version 3 uses the earliest worker start and the latest worker finish,
/// observes the full output of every write pass and checks private cache fit.
/// Version 3.0.1 records the worker policy and the buffer budget used for sizing.
/// Version 3.1.0 records every probe and confirms threshold crossings.
/// Version 3.1.1 rechecks live headroom before each buffer preparation.
/// Version 3.1.2 records and checks the allowed cache domains in the agent.
/// Version 4 removes the fixed cap on the agent's growth allowance. The
/// budget and the projected evidence that can constrain it are both signed.
pub const VERSION: &str = "4.0.0";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "memory.bandwidth";

/// Target multiple of the representative last-level cache. A machine
/// may have several independent caches within the permitted CPU set.
pub const LLC_MULTIPLE: u64 = 4;

/// Working set assumed when the host reports no cache topology at all - common
/// inside containers and on some hypervisors. It cannot establish DRAM residency.
pub const FALLBACK_LLC_BYTES: u64 = 32 << 20;

/// Floor on the per-thread DRAM working set for the single-threaded shape.
const MIN_WORKING_SET: u64 = 32 << 20;

/// Ceiling on the per-thread DRAM working set.
///
/// The ceiling keeps the peak allocation bounded independently of
/// what cache size the host claims - some hypervisors report the whole host's
/// L3 to a two-vCPU guest.
const MAX_WORKING_SET: u64 = 512 << 20;

/// Multiple of *private* L2 that each thread's stream must exceed.
///
/// The aggregate rule alone is not sufficient for the multi-threaded shape: on
/// a very wide machine, dividing the aggregate across threads can leave each
/// thread with a slice that fits in its own private L2, at which point the
/// thread never reaches the shared cache or DRAM at all.
const L2_MULTIPLE: u64 = 4;

/// Largest share of *available* memory used for the working buffers.
const BUDGET_DIVISOR: u64 = 4;
pub const MEMORY_BUDGET_FRACTION: f64 = 1.0 / BUDGET_DIVISOR as f64;

/// Exact whole-byte ceiling for both the frozen plan and live checks.
pub const fn buffer_budget_bytes(available: u64) -> u64 {
    available / BUDGET_DIVISOR
}

/// Working-set multiple below which a DRAM figure is no longer credible: the
/// cache would hold too much of it. Reaching this triggers a warning and a
/// `Degraded` result rather than a quiet lie.
const MIN_CREDIBLE_MULTIPLE: u64 = 2;

/// Assumed L2 size. The cache-resident scan targets half this size.
const FALLBACK_CACHE_BYTES: u64 = 256 << 10;

/// Bytes per payload element. Every streaming kernel here walks `u64`.
const ELEM: u64 = 8;

/// Bytes per permutation entry. `u32` indices halve the index stream's own
/// memory traffic and still cover working sets up to 32 GiB.
const INDEX_BYTES: u64 = 4;

/// Triad is the heaviest pattern: three live buffers at once.
const PEAK_BUFFERS: u64 = 3;

/// Scalar for the Triad kernel. Any value works; a non-trivial one keeps the
/// multiply from being folded away.
const TRIAD_SCALAR: u64 = 3;

/// Dependent loads one latency pass performs.
///
/// The chase is *chunked* rather than traversing its whole cycle. At DRAM
/// latency a full traversal of a working set sized for bandwidth takes tens of
/// seconds - one 512 MiB cycle at 100 ns a step is over ten - which cannot be
/// calibrated down to a repetition target and would make a "quick" profile take
/// the better part of an hour on its own.
///
/// The cursor persists across passes *and* across repetitions, so successive
/// chunks keep advancing through the cycle instead of re-walking the prefix the
/// last chunk just pulled into cache. Different slots can share a cache line,
/// and a chunk can wrap around a small working set. Misses are not guaranteed.
const LATENCY_STEPS_PER_PASS: u64 = 1 << 16;
const SINGLE: &str = "single";
const MULTI: &str = "multi";

// ---------------------------------------------------------------------------
// Access patterns
// ---------------------------------------------------------------------------

/// One memory access pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    SequentialRead,
    SequentialWrite,
    SequentialCopy,
    Triad,
    RandomRead,
    CacheRead,
    LatencyRandom,
}

impl Access {
    /// Every pattern, in execution order.
    const ALL: [Access; 7] = [
        Self::SequentialRead,
        Self::SequentialWrite,
        Self::SequentialCopy,
        Self::Triad,
        Self::RandomRead,
        Self::CacheRead,
        Self::LatencyRandom,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::SequentialRead => "sequential_read",
            Self::SequentialWrite => "sequential_write",
            Self::SequentialCopy => "sequential_copy",
            Self::Triad => "triad",
            Self::RandomRead => "random_read",
            Self::CacheRead => "cache_read",
            Self::LatencyRandom => "latency_random",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::SequentialRead => "Sequential read",
            Self::SequentialWrite => "Sequential write",
            Self::SequentialCopy => "Sequential copy",
            Self::Triad => "Triad (a = b + k*c)",
            Self::RandomRead => "Random read",
            Self::CacheRead => "Cache-resident read",
            Self::LatencyRandom => "Random access latency",
        }
    }

    fn unit(self) -> &'static str {
        match self {
            Self::LatencyRandom => "ns",
            _ => "MiB/s",
        }
    }

    fn direction(self) -> Direction {
        match self {
            // A latency measurement is inverted exactly once, in the scoring
            // crate. Nothing here may look at this beyond reporting it.
            Self::LatencyRandom => Direction::LowerIsBetter,
            _ => Direction::HigherIsBetter,
        }
    }

    /// Latency is a property of one dependent access chain. Running it on every
    /// core measures contention between cores, which is a real effect but a
    /// different quantity - reporting it under the same name would blur two
    /// things a reader needs kept apart.
    fn has_multi_shape(self) -> bool {
        self != Self::LatencyRandom
    }

    /// Payload buffers this pattern needs live at once.
    ///
    /// The pointer chase needs none: it walks its permutation array and never
    /// touches a payload buffer, so allocating one would be working set that is
    /// paid for and never read.
    fn buffers(self) -> u64 {
        match self {
            Self::LatencyRandom => 0,
            Self::SequentialCopy => 2,
            Self::Triad => 3,
            _ => 1,
        }
    }

    /// Entries in this pattern's index permutation, for a working set of
    /// `bytes`.
    ///
    /// The permutation is `u32`, so covering a given working set with the chase
    /// takes twice as many entries as a `u64` payload buffer would. Sizing it
    /// as though the entries were 8 bytes wide - the mistake this method exists
    /// to prevent - gives the chase half the working set it was supposed to
    /// have, which on a machine with a large last-level cache is enough for it
    /// to partly fit and report a latency the hardware cannot deliver.
    fn permutation_entries(self, bytes: u64) -> usize {
        match self {
            Self::LatencyRandom => (bytes / INDEX_BYTES).max(1) as usize,
            // The gather indexes a `u64` payload buffer, so there is one entry
            // per payload element.
            Self::RandomRead => (bytes / ELEM).max(1) as usize,
            _ => 0,
        }
    }

    /// Peak live kernel buffers at first touch. The shuffle order and
    /// successor mapping coexist until the permutation is complete.
    /// Worker stacks and allocator overhead are outside this budget.
    fn preparation_bytes(self, bytes: u64, threads: usize) -> u64 {
        let indexes = (self.permutation_entries(bytes) as u64).saturating_mul(2 * INDEX_BYTES);
        bytes
            .saturating_mul(self.buffers())
            .saturating_add(indexes)
            .saturating_mul(threads as u64)
    }

    /// True when the pattern deliberately fits inside cache.
    fn is_cache_resident(self) -> bool {
        self == Self::CacheRead
    }

    /// Logical payload bytes, counting both directions for Copy and Triad.
    /// Excludes the gather index stream, cache lines, write allocation and
    /// physical bus traffic. The accounting convention alone is shared with STREAM.
    fn bytes_per_pass(self, bytes: u64) -> f64 {
        let streams = match self {
            Self::SequentialRead | Self::SequentialWrite | Self::RandomRead | Self::CacheRead => 1,
            // one read + one write
            Self::SequentialCopy => 2,
            // two reads + one write
            Self::Triad => 3,
            // Not a bandwidth figure; reported in nanoseconds per load.
            Self::LatencyRandom => 1,
        };
        (bytes * streams) as f64
    }
}

// ---------------------------------------------------------------------------
// Sizing
// ---------------------------------------------------------------------------

/// The working-set sizing decision, recorded in the bundle so a reader can see
/// exactly what was measured and why.
///
/// # Why the two shapes get different sizes
///
/// Single uses one buffer per stream. Multi splits its target across
/// workers, with a second target based on the representative L2. Scaling
/// by a full LLC per worker could request 64 GiB for just one stream on a
/// 64-core machine with one 256 MiB LLC. The converse is also possible.
/// Several LLCs can fit the entire aggregate. The agent records both the
/// original v3 sizing decision and a separate check across those domains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Threads the multi-threaded shape will use.
    pub threads: u64,
    /// Working set for the single-threaded shape, in bytes.
    pub single_bytes: u64,
    /// Per-thread working set for the multi-threaded shape, in bytes.
    pub multi_bytes: u64,
    /// Per-thread cache-resident working set, in bytes.
    pub cache_bytes: u64,
    /// Last-level cache the sizing was based on.
    pub llc_bytes: u64,
    /// True when the host reported no cache topology and a default was used.
    pub llc_assumed: bool,
    /// Per-core cache reference used to size and validate worker slices.
    pub l2_bytes: u64,
    pub l2_assumed: bool,
    /// True when the memory budget forced the single-threaded working set below
    /// [`MIN_CREDIBLE_MULTIPLE`] times the last-level cache.
    pub single_contaminated: bool,
    /// True if the aggregate misses the LLC threshold or a slice misses the L2 threshold.
    pub multi_contaminated: bool,
    /// Upper bound on the live working buffers, including temporary permutations.
    pub peak_alloc_bytes: u64,
    /// Maximum permitted working buffer allocation.
    pub budget_bytes: u64,
}

impl Plan {
    /// Effective available memory needed to fit the smallest triad within
    /// the working-buffer budget. Applies once per team, including endurance.
    pub fn minimum_available_bytes(threads: usize) -> u64 {
        (threads.max(1) as u64).saturating_mul(page_floor() * PEAK_BUFFERS * BUDGET_DIVISOR)
    }

    /// Chooses working-set sizes for `threads` threads on this machine.
    ///
    /// Two constraints pull against each other: the working set must be a
    /// documented multiple of last-level cache to mean anything, and the total
    /// allocation must stay well inside available memory so the module is safe
    /// on a machine that is already serving traffic. When they cannot both be
    /// satisfied the budget wins - a benchmark that swaps measures the swap
    /// device - and the compromise is recorded rather than hidden.
    pub fn for_machine(facts: &MachineFacts, threads: usize) -> Self {
        Self::sized(facts, threads, None)
    }

    fn sized(facts: &MachineFacts, threads: usize, fixed_bytes: Option<u64>) -> Self {
        let threads = threads.max(1) as u64;
        let llc_assumed = facts.last_level_cache_bytes.unwrap_or_default() == 0;
        let l2_assumed = facts.l2_cache_bytes.unwrap_or_default() == 0;
        let llc = facts
            .last_level_cache_bytes
            .filter(|v| *v > 0)
            .unwrap_or(FALLBACK_LLC_BYTES);
        let l2 = facts
            .l2_cache_bytes
            .filter(|v| *v > 0)
            .unwrap_or(FALLBACK_CACHE_BYTES);

        // Unknown available memory is treated as constrained, not as unlimited
        // - the same rule preflight applies to unknown free disk space.
        let budget = facts.available_bytes.map_or_else(
            || MIN_WORKING_SET * threads.min(4) * PEAK_BUFFERS,
            buffer_budget_bytes,
        );
        // Triad is the heaviest pattern: three live buffers per thread.
        let affordable =
            |thread_count: u64| budget / thread_count.saturating_mul(PEAK_BUFFERS).max(1);

        let aggregate_target = llc.saturating_mul(LLC_MULTIPLE);

        let single_bytes = fixed_bytes.unwrap_or_else(|| {
            align_down(
                aggregate_target
                    .clamp(MIN_WORKING_SET, MAX_WORKING_SET)
                    .min(affordable(1))
                    .max(page_floor()),
            )
        });

        // A one-worker multi shape executes exactly the single-worker kernel.
        // Aim for the private L2 multiple, subject to the same hard byte cap.
        let multi_bytes = if threads == 1 {
            single_bytes
        } else {
            fixed_bytes.unwrap_or_else(|| {
                align_down(
                    (aggregate_target / threads)
                        .max(l2.saturating_mul(L2_MULTIPLE))
                        .min(MAX_WORKING_SET)
                        .min(affordable(threads))
                        .max(page_floor()),
                )
            })
        };

        let credible = llc.saturating_mul(MIN_CREDIBLE_MULTIPLE);
        let private = l2.saturating_mul(MIN_CREDIBLE_MULTIPLE);
        let single_contaminated = single_bytes < credible.max(private);
        let multi_contaminated =
            multi_bytes.saturating_mul(threads) < credible || multi_bytes < private;

        // The cache-resident set targets half of L2: large enough to be a real
        // stream, small enough that it cannot escape into DRAM.
        let cache_bytes = align_down(
            (l2 / 2)
                .clamp(page_floor(), single_bytes.min(multi_bytes))
                .max(page_floor()),
        );

        Self {
            threads,
            single_bytes,
            multi_bytes,
            cache_bytes,
            llc_bytes: llc,
            llc_assumed,
            l2_bytes: l2,
            l2_assumed,
            budget_bytes: budget,
            single_contaminated,
            multi_contaminated,
            peak_alloc_bytes: single_bytes.saturating_mul(PEAK_BUFFERS).max(
                multi_bytes
                    .saturating_mul(PEAK_BUFFERS)
                    .saturating_mul(threads),
            ),
        }
    }

    fn validate(self) -> Result<(), ModuleError> {
        if self.peak_alloc_bytes > self.budget_bytes {
            return Err(ModuleError::Precondition(format!(
                "memory buffers need up to {} bytes, above the {} byte budget",
                self.peak_alloc_bytes, self.budget_bytes
            )));
        }
        Ok(())
    }

    /// Working set one thread streams, for this access pattern and shape.
    fn bytes(self, access: Access, threads: usize) -> u64 {
        if access.is_cache_resident() {
            self.cache_bytes
        } else if threads <= 1 {
            self.single_bytes
        } else {
            self.multi_bytes
        }
    }
}

/// Smallest buffer size. The fixed granularity is independent of OS page size.
fn page_floor() -> u64 {
    4096
}

/// Round the length down in 4 KiB units. This does not align the allocation.
fn align_down(bytes: u64) -> u64 {
    let aligned = bytes & !(4096 - 1);
    aligned.max(4096)
}

// ---------------------------------------------------------------------------
// Per-thread state
// ---------------------------------------------------------------------------

struct Control<'a> {
    reporter: &'a dyn ModuleReporter,
    deadline: Option<Instant>,
}

impl Control<'_> {
    fn check(&self) -> Result<(), ModuleError> {
        if self.reporter.is_cancelled() {
            Err(ModuleError::Cancelled)
        } else if self.deadline.is_some_and(|limit| Instant::now() >= limit) {
            Err(ModuleError::Workload(
                "memory diagnostic time limit exceeded".into(),
            ))
        } else {
            Ok(())
        }
    }
}

fn reserved<T>(len: usize) -> Result<Vec<T>, ModuleError> {
    let mut values = Vec::new();
    values.try_reserve_exact(len).map_err(|_| {
        ModuleError::Workload("cannot reserve memory for benchmark buffers or workers".into())
    })?;
    Ok(values)
}

/// One thread's buffers, allocated and first-touched before any timing.
///
/// Reused across every repetition of a shape: a half-gigabyte allocation plus
/// its page faults runs to hundreds of milliseconds, which would swamp a 200 ms
/// repetition if it happened inside one.
#[derive(Default)]
struct WorkingSet {
    a: Vec<u64>,
    b: Vec<u64>,
    c: Vec<u64>,
    /// A single cycle visiting every slot exactly once, for the pointer chase
    /// and the random gather. `u32` indices halve the index stream's own
    /// memory traffic and cover working sets up to 32 GiB of `u64`.
    permutation: Vec<u32>,
    /// Where the pointer chase has reached. Persists across passes and
    /// repetitions so the chase keeps advancing through the cycle rather than
    /// re-walking a prefix that is already in cache.
    cursor: u32,
    /// Carry the fill pattern across calibration, warm-ups and repetitions.
    fill_value: u64,
}

impl WorkingSet {
    /// Allocates and first-touches everything `access` needs to stream `bytes`.
    ///
    /// Each worker has disjoint storage and a distinct permutation seed.
    fn prepare(
        access: Access,
        bytes: u64,
        seed: u64,
        control: &Control<'_>,
    ) -> Result<Self, ModuleError> {
        let elements = (bytes / ELEM).max(1) as usize;
        let buffers = access.buffers();

        // Use a nonzero fill to fault in the buffers before timing. Observe
        // them even when the first operation will overwrite every element.
        let fill = |count: u64, value: u64| -> Result<Vec<u64>, ModuleError> {
            if buffers < count {
                return Ok(Vec::new());
            }
            control.check()?;
            let mut values = reserved(elements)?;
            values.resize(elements, value);
            black_box(values.as_slice());
            Ok(values)
        };

        Ok(Self {
            a: fill(1, 1)?,
            b: fill(2, 2)?,
            c: fill(3, 3)?,
            permutation: match access.permutation_entries(bytes) {
                0 => Vec::new(),
                entries => permutation(entries, seed, control)?,
            },
            cursor: 0,
            fill_value: 1,
        })
    }
}

/// Use the coordinator directly for a single state. For larger teams, keep
/// every worker out of the barrier until all spawns have succeeded. An early
/// return drops the launch lock with a false value and scope joins the team.
fn with_workers<T: Send>(
    states: &mut [WorkingSet],
    control: &Control<'_>,
    work: impl Fn(usize, &mut WorkingSet) -> Result<T, ModuleError> + Sync,
) -> Result<Vec<T>, ModuleError> {
    use std::sync::{Barrier, RwLock};
    let n = states.len();
    let mut results = reserved(n)?;
    match states {
        [] => return Err(ModuleError::Precondition("empty memory worker team".into())),
        [state] => {
            control.check()?;
            results.push(work(0, state)?);
            return Ok(results);
        }
        _ => {}
    }

    let launched = RwLock::new(false);
    let start = Barrier::new(n);
    std::thread::scope(|scope| {
        let mut handles = reserved(n)?;
        let launch_error = || ModuleError::Workload("memory worker launch failed".into());
        let mut ready = launched.write().map_err(|_| launch_error())?;
        for (index, state) in states.iter_mut().enumerate() {
            control.check()?;
            let (launched, start, work) = (&launched, &start, &work);
            let handle = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    if !*launched.read().map_err(|_| launch_error())? {
                        return Err(launch_error());
                    }
                    start.wait();
                    work(index, state)
                })
                .map_err(|_| launch_error())?;
            handles.push(handle);
        }
        control.check()?;
        *ready = true;
        drop(ready);

        // No completion barrier. A failed worker cannot strand its peers.
        let mut failure = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(result)) => results.push(result),
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(_) => {
                    failure.get_or_insert_with(|| {
                        ModuleError::Workload("memory worker panicked".into())
                    });
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(results),
        }
    })
}

const WORKER_SEED_STEP: u64 = 0x9E37_79B9;

/// Single-thread placement stays on the coordinator. Multi-thread preparation
/// and measurement are separate unpinned teams with no affinity guarantee.
fn prepare_states(
    access: Access,
    bytes: u64,
    threads: usize,
    seed: u64,
    control: &Control<'_>,
) -> Result<Vec<WorkingSet>, ModuleError> {
    let mut states = reserved(threads)?;
    states.resize_with(threads, WorkingSet::default);
    with_workers(&mut states, control, |index, state| {
        let worker_seed = seed ^ (index as u64).wrapping_mul(WORKER_SEED_STEP);
        *state = WorkingSet::prepare(access, bytes, worker_seed, control)?;
        Ok(())
    })?;
    Ok(states)
}

/// A random permutation of `0..len` as a single cycle.
///
/// Built with a Sattolo shuffle rather than Fisher-Yates: Sattolo produces a
/// permutation with exactly one cycle of full length, which is what a pointer
/// chase needs. A Fisher-Yates shuffle can decompose into several short cycles,
/// and a chase that falls into a short one would sit in cache and report a
/// latency several times better than the machine can actually deliver.
fn permutation(len: usize, seed: u64, control: &Control<'_>) -> Result<Vec<u32>, ModuleError> {
    control.check()?;
    let limit = u32::try_from(len)
        .map_err(|_| ModuleError::Precondition("permutation too large".into()))?;
    let mut order = reserved(len)?;
    order.extend(0..limit);
    if len < 2 {
        return Ok(order);
    }
    let mut rng = SplitMix64::new(seed);
    // Preserve the visit order and seed mapping of the existing corpus.
    for i in (1..len).rev() {
        if i.is_multiple_of(1 << 18) {
            control.check()?;
        }
        let j = (rng.next_u64() % i as u64) as usize;
        order.swap(i, j);
    }
    let mut next = reserved(len)?;
    next.resize(len, 0u32);
    for (index, window) in order.windows(2).enumerate() {
        if index.is_multiple_of(1 << 18) {
            control.check()?;
        }
        next[window[0] as usize] = window[1];
    }
    if let (Some(last), Some(first)) = (order.last(), order.first()) {
        next[*last as usize] = *first;
    }
    Ok(next)
}

// ---------------------------------------------------------------------------
// Kernels
// ---------------------------------------------------------------------------

const GATHER_BATCH_ELEMENTS: usize = 1 << 18;

/// A reporter can lock shared state. Do not send an entire team to that
/// lock as the barrier opens, or on every short cache scan. Check between
/// batches of at most 8 MiB of scan payload or 2 MiB of gathers. An individual
/// scan is indivisible, as is a single 65,536-link chase. Launch and completion
/// checks are outside the worker timing interval.
fn passes_per_check(access: Access, elements: usize) -> u64 {
    let batch = match access {
        Access::LatencyRandom => return 1,
        Access::RandomRead => GATHER_BATCH_ELEMENTS,
        _ => (8 << 20) / ELEM as usize,
    };
    (batch / elements.max(1)).max(1) as u64
}

/// Runs `passes` passes of `access` over `state`, returning a value derived
/// from the work so nothing can be optimised away.
///
/// Every kernel is written as a plain loop over slices. Hand-written SIMD would
/// measure what a specialist can extract rather than what a normal optimised
/// program achieves, which is the same choice `cpu.mixed` makes and is
/// disclosed as a limitation in both.
fn execute(
    access: Access,
    state: &mut WorkingSet,
    passes: u64,
    control: &Control<'_>,
) -> Result<u64, ModuleError> {
    let mut acc = 0u64;
    let interval = passes_per_check(access, state.a.len());
    for pass in 0..passes {
        if pass > 0 && pass.is_multiple_of(interval) {
            control.check()?;
        }
        match access {
            Access::SequentialRead | Access::CacheRead => {
                let mut sum = 0u64;
                for value in black_box(&state.a).iter() {
                    sum = sum.wrapping_add(*value);
                }
                acc = acc.wrapping_add(sum);
            }
            Access::SequentialWrite => {
                state.fill_value = state.fill_value.wrapping_add(1);
                let value = state.fill_value;
                for slot in black_box(&mut state.a).iter_mut() {
                    *slot = value;
                }
                acc = acc.wrapping_add(black_box(state.a.as_slice())[0]);
            }
            Access::SequentialCopy => {
                let (dst, src) = (&mut state.a, &state.b);
                dst.copy_from_slice(black_box(src));
                acc = acc.wrapping_add(black_box(dst.as_slice())[0]);
            }
            Access::Triad => {
                let (dst, b, c) = (&mut state.a, &state.b, &state.c);
                for ((slot, x), y) in dst.iter_mut().zip(black_box(b)).zip(black_box(c)) {
                    *slot = x.wrapping_add(TRIAD_SCALAR.wrapping_mul(*y));
                }
                acc = acc.wrapping_add(black_box(dst.as_slice())[0]);
            }
            Access::RandomRead => {
                // Independent gathers: the index stream is sequential, the
                // payload access is scattered, and the loads do not depend on
                // each other, so this measures random-access *throughput*
                // rather than latency. `latency_random` is the dependent one.
                let a = black_box(&state.a);
                let mut sum = 0u64;
                for (index, chunk) in black_box(&state.permutation)
                    .chunks(GATHER_BATCH_ELEMENTS)
                    .enumerate()
                {
                    if index > 0 {
                        control.check()?;
                    }
                    for index in chunk {
                        sum = sum.wrapping_add(a[*index as usize]);
                    }
                }
                acc = acc.wrapping_add(sum);
            }
            Access::LatencyRandom => {
                // A single dependent chain: each load's address comes from the
                // previous load's result. Timing includes loop overhead and
                // address translation. The hit rate is not measured.
                let mut cursor = state.cursor;
                {
                    let next = black_box(&state.permutation);
                    for _ in 0..LATENCY_STEPS_PER_PASS {
                        cursor = next[cursor as usize];
                    }
                }
                // Carried forward so the next chunk continues the cycle.
                state.cursor = cursor;
                acc = acc.wrapping_add(cursor as u64);
            }
        }
    }
    Ok(black_box(acc))
}

/// Span the earliest start and latest end even if different workers set them.
fn worker_span(windows: &[(Instant, Instant)]) -> Result<Duration, ModuleError> {
    if windows.iter().any(|(start, end)| end < start) {
        return Err(ModuleError::Workload(
            "invalid memory timing interval".into(),
        ));
    }
    let (start, end) = windows
        .iter()
        .copied()
        .reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))
        .ok_or_else(|| ModuleError::Workload("no memory timing intervals".into()))?;
    Ok(end.duration_since(start))
}

fn time_shape(
    access: Access,
    plan: &Plan,
    states: &mut [WorkingSet],
    passes: u64,
    control: &Control<'_>,
) -> Result<Duration, ModuleError> {
    let bytes = plan.bytes(access, states.len());
    let elements = (bytes / ELEM) as usize;
    if passes == 0
        || states.iter().any(|state| {
            state.permutation.len() != access.permutation_entries(bytes)
                || (access.buffers() >= 1 && state.a.len() != elements)
                || (access.buffers() >= 2 && state.b.len() != elements)
                || (access.buffers() >= 3 && state.c.len() != elements)
        })
    {
        return Err(ModuleError::Workload("incomplete memory workload".into()));
    }
    let windows = with_workers(states, control, |_, state| {
        let start = Instant::now();
        execute(access, state, passes, control)?;
        Ok((start, Instant::now()))
    })?;
    control.check()?;
    worker_span(&windows)
}

/// Calibration can grow a probe below clock resolution. A retained sample
/// must have a positive duration before any rate is calculated.
fn observation(
    access: Access,
    bytes: u64,
    threads: usize,
    passes: u64,
    elapsed: Duration,
) -> Result<(f64, f64), ModuleError> {
    if elapsed.is_zero() || threads == 0 || passes == 0 {
        return Err(ModuleError::Workload("empty memory observation".into()));
    }
    let seconds = elapsed.as_secs_f64();
    let work = passes as f64 * threads as f64;

    let value = if access == Access::LatencyRandom {
        (seconds * 1e9) / (LATENCY_STEPS_PER_PASS as f64 * work)
    } else {
        let traffic = access.bytes_per_pass(bytes) * work;
        traffic / (1024.0 * 1024.0) / seconds
    };
    Ok((value, seconds * 1000.0))
}

// ---------------------------------------------------------------------------
// The module
// ---------------------------------------------------------------------------

const DIAGNOSTIC_LIMIT: Duration = Duration::from_secs(60);

/// Diagnostic only. Preparation, every probe and every repetition stay on
/// the same two threads. The scheduler is still free to migrate either one.
/// The controller waits for both successful preparations before dispatch.
/// Only a successful pair of commands may enter the start barrier.
fn persistent_pair<T>(
    access: Access,
    bytes: u64,
    seed: u64,
    control: &Control<'_>,
    drive: impl FnOnce(&mut dyn FnMut(u64) -> Result<Duration, ModuleError>) -> Result<T, ModuleError>,
) -> Result<T, ModuleError> {
    use std::sync::{mpsc, Barrier};

    let failure = || ModuleError::Workload("persistent memory worker stopped".into());
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(2);
        // Drop all channel endpoints before joining on every return path,
        // including allocation failures and partial launches.
        let outcome = (|| {
            let mut workers = Vec::with_capacity(2);
            for index in 0..2u64 {
                control.check()?;
                let (send, commands) = mpsc::sync_channel(0);
                let (reply, receive) = mpsc::sync_channel(0);
                let start = &barrier;
                let handle = std::thread::Builder::new()
                    .spawn_scoped(scope, move || -> Result<(), ModuleError> {
                        let worker_seed = seed ^ index.wrapping_mul(WORKER_SEED_STEP);
                        let mut state = WorkingSet::prepare(access, bytes, worker_seed, control)?;
                        if reply.send(None).is_err() {
                            return Ok(());
                        }
                        while let Ok(passes) = commands.recv() {
                            // No fallible work between receiving a command
                            // and rendezvous. Neither worker leaves the loop
                            // until its result is collected or the driver exits.
                            start.wait();
                            let begin = Instant::now();
                            execute(access, &mut state, passes, control)?;
                            if reply.send(Some((begin, Instant::now()))).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    })
                    .map_err(|_| failure())?;
                handles.push(handle);
                workers.push((send, receive));
            }
            for (_, receive) in &workers {
                if receive.recv().map_err(|_| failure())?.is_some() {
                    return Err(failure());
                }
            }
            drive(&mut |passes| {
                control.check()?;
                if passes == 0 {
                    return Err(ModuleError::Workload("empty memory workload".into()));
                }
                for (send, _) in &workers {
                    send.send(passes).map_err(|_| failure())?;
                }
                let mut windows = Vec::with_capacity(2);
                for (_, receive) in &workers {
                    windows.push(receive.recv().map_err(|_| failure())?.ok_or_else(failure)?);
                }
                control.check()?;
                worker_span(&windows)
            })
        })();
        let mut error = None;
        for handle in handles {
            if let Err(e) = handle.join().unwrap_or_else(|_| Err(failure())) {
                error.get_or_insert(e);
            }
        }
        error.map_or(outcome, Err)
    })
}

/// A single, bounded experiment. None of these options is part of the agent's
/// ModuleParams, so the scored path always uses its native plan and seed.
#[derive(Debug, Clone, Copy)]
pub struct MemoryDiagnostic {
    access: Access,
    threads: usize,
    bytes: u64,
    min_passes: u64,
    persistent_workers: bool,
    seed: u64,
}

impl MemoryDiagnostic {
    /// A raw read at a requested size. The caller supplies the footprint
    /// independently of the machine's cache sizes. Residency remains unknown.
    #[cfg(feature = "cache-diagnostic")]
    pub fn cache_read(kib: u64, workers: u64) -> Result<Self, ModuleError> {
        if !(32..=2048).contains(&kib) || !kib.is_multiple_of(4) || !(1..=8).contains(&workers) {
            return Err(ModuleError::Precondition(
                "cache read needs 32 to 2048 KiB in multiples of 4 and 1 to 8 workers".into(),
            ));
        }
        Ok(Self {
            access: Access::CacheRead,
            threads: workers as usize,
            bytes: kib << 10,
            min_passes: 1,
            persistent_workers: false,
            seed: CORPUS_SEED,
        })
    }

    /// Reproducible request metadata, even if memory admission fails before
    /// the first allocation. No timing or calibrated work is implied here.
    pub fn settings(self) -> serde_json::Value {
        let shape = if self.threads == 1 { SINGLE } else { MULTI };
        let settings = serde_json::json!({
            "metric": format!("{}.{shape}", self.access.key()),
            "threads": self.threads,
            "persistent_workers": self.persistent_workers,
            "working_set_bytes_per_worker": self.bytes,
            "min_passes": self.min_passes,
            "time_limit_s": DIAGNOSTIC_LIMIT.as_secs(),
            "seed": self.seed.to_string(),
            "unit": self.access.unit(),
        });
        #[cfg(feature = "cache-diagnostic")]
        if self.access.is_cache_resident() {
            let mut settings = settings;
            settings["working_set_source"] = "explicit_kib".into();
            settings["cache_residency"] = "unknown".into();
            return settings;
        }
        settings
    }

    /// Reuse each preparation worker only for the bounded two-worker study.
    pub fn with_persistent_workers(mut self) -> Result<Self, ModuleError> {
        #[cfg(feature = "cache-diagnostic")]
        if self.access.is_cache_resident() {
            return Err(ModuleError::Precondition(
                "cache read uses fresh workers".into(),
            ));
        }
        if self.threads != 2 {
            return Err(ModuleError::Precondition(
                "persistent workers require a multi-thread metric".into(),
            ));
        }
        self.persistent_workers = true;
        Ok(self)
    }

    /// The metric suffix selects one or two workers. An explicit buffer size
    /// cannot represent the cache-resident metric, which derives from L2.
    pub fn new(
        metric: &str,
        working_set_mib: u64,
        min_passes: u64,
        seed: Option<u64>,
    ) -> Result<Self, ModuleError> {
        if !(1..=256).contains(&working_set_mib) || !(1..=4).contains(&min_passes) {
            return Err(ModuleError::Precondition(
                "memory diagnostic needs 1 to 256 MiB per buffer and a minimum of 1 to 4 passes"
                    .into(),
            ));
        }
        let (key, shape) = metric.split_once('.').unwrap_or_default();
        let access = Access::ALL
            .into_iter()
            .find(|access| access.key() == key && !access.is_cache_resident())
            .ok_or_else(|| {
                ModuleError::Precondition("expected a non-cache memory metric".into())
            })?;
        let threads = match shape {
            SINGLE => 1,
            MULTI if access.has_multi_shape() => 2,
            _ => {
                return Err(ModuleError::Precondition(
                    "unsupported memory metric shape".into(),
                ))
            }
        };
        Ok(Self {
            access,
            threads,
            bytes: working_set_mib << 20,
            min_passes,
            persistent_workers: false,
            seed: seed.unwrap_or(CORPUS_SEED),
        })
    }
}

/// A diagnostic may hit its cooperative deadline after several successful
/// repetitions. Retain the finished work independently of the harness result.
/// Only diagnostics append to the trace. Scored runs allocate no extra samples.
#[derive(Default)]
struct DiagnosticTrace {
    probes: Vec<serde_json::Value>,
    calibrated: Option<u64>,
    samples: Vec<MetricSample>,
}

impl DiagnosticTrace {
    fn context(&self, d: MemoryDiagnostic, target_ms: u64, budget: u64) -> serde_json::Value {
        let mut context = d.settings();
        context["target_rep_ms"] = target_ms.into();
        context["budget_bytes"] = budget.into();
        context["calibrated_passes"] = self.calibrated.into();
        context["effective_passes"] = self.calibrated.map(|n| n.max(d.min_passes)).into();
        context["probes"] = serde_json::json!(self.probes);
        context
    }
}

#[derive(Debug)]
pub struct MemoryBandwidth {
    manifest: ModuleManifest,
}

impl Default for MemoryBandwidth {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryBandwidth {
    /// Complete set of ordinary measured shapes. No allocation of working sets
    /// or execution of kernels is required to inspect the catalogue.
    pub fn metric_specs() -> Vec<(String, &'static str, Direction)> {
        let mut specs = Vec::new();
        for access in Access::ALL {
            for shape in [SINGLE, MULTI] {
                if shape == SINGLE || access.has_multi_shape() {
                    specs.push((
                        format!("{}.{shape}", access.key()),
                        access.unit(),
                        access.direction(),
                    ));
                }
            }
        }
        specs
    }

    /// Characterise one metric without consulting any scoring or reporting
    /// policy. The caller supplies a current effective memory bound.
    pub fn characterise(
        &self,
        profile: darcbench_protocol::Profile,
        diagnostic: MemoryDiagnostic,
        available_bytes: u64,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        let mut params = ModuleParams::for_profile(profile);
        params.threads = diagnostic.threads;
        params.facts.available_bytes = Some(available_bytes);
        self.run_plan(&params, reporter, Some(diagnostic))
    }

    pub fn new() -> Self {
        // Justified `expect`: `MODULE_ID` is a compile-time constant whose
        // validity under the ModuleId grammar is asserted by a unit test in
        // this file. There is no runtime input here to fail on.
        #[allow(clippy::expect_used)]
        let id = ModuleId::new(MODULE_ID).expect("MODULE_ID is a valid module id");
        Self {
            manifest: ModuleManifest {
                id,
                version: VERSION.to_string(),
                title: "Memory bandwidth and latency".to_string(),
                purpose: "Measure streaming throughput, random gathers and dependent-load latency \
                          using working sets sized from reported cache capacity and constrained by \
                          available memory."
                    .to_string(),
                repetition_policy: RepetitionPolicy::AdaptiveCpuMemory,
                safety_class: SafetyClass::ComputeIntensive,
                dependencies: vec![],
                max_bytes_written: 0,
                max_network_bytes: 0,
                cleanup: "None required: the module allocates only heap memory, which is \
                          released when it returns, including on cancellation."
                    .to_string(),
                validation: vec![
                    "Each profile requests at least 5 measured repetitions per metric.".to_string(),
                    "Agent runs fix workers from the signed inventory and report the buffer budget used to size all shapes.".to_string(),
                    "Measured repetitions below 20 ms are retained and flagged.".to_string(),
                    "An aggregate below twice LLC or a worker slice below twice L2 raises a \
                     memory pressure warning."
                        .to_string(),
                    "Agent runs flag incomplete cache coverage, a working set below twice the eligible cache capacity or a cache probe larger than its shared L2 allowance.".to_string(),
                    "High variance requires both CV and scaled relative MAD above 0.15."
                        .to_string(),
                ],
                limitations: vec![
                    "The plan uses one representative cache. The agent checks the largest simultaneous capacity under the allowed affinity. Scheduling, migration, other users and DRAM residency remain uncertain. Working buffer estimates exclude worker stacks and allocator overhead.".to_string(),
                    "Single-thread buffers are prepared by the measuring thread. Multi-thread \
                     preparation and measurement use separate unpinned teams. NUMA locality and \
                     thread migration depend on the operating system."
                        .to_string(),
                    "Compiler vectorisation and the implementation of slice copying depend on the \
                     build and platform. The kernels use no explicit SIMD or non-temporal stores."
                        .to_string(),
                    "Throughput counts logical payload bytes. Copy counts two streams and Triad \
                     three. Gathers exclude index traffic. No hardware counters measure physical \
                     bus traffic."
                        .to_string(),
                    "Dependent-load latency includes loop overhead, cache hits and translation \
                     costs. Page size, placement and memory pressure can affect the result."
                        .to_string(),
                ],
                comparability: vec![
                    "module.version".to_string(),
                    // `platform.architecture`, not `cpu.architecture`: the inventory puts it
                    // there, and the name it was declared under for two phases resolved to
                    // nothing at all.
                    "platform.architecture".to_string(),
                    "agent.build_target".to_string(),
                    // The key the context actually carries. `params.threads` was the name
                    // of the input rather than of the recorded fact.
                    "threads".to_string(),
                    "plan.single_bytes".to_string(),
                    "plan.multi_bytes_per_thread".to_string(),
                    "plan.llc_bytes".to_string(),
                    "plan.cache_bytes".to_string(),
                    "plan.llc_assumed".to_string(),
                    "plan.l2_assumed".to_string(),
                    "plan.l2_bytes".to_string(),
                    "calibration_policy".to_string(),
                    "cache_domains".to_string(),
                ],
                // Memory bandwidth is physically steadier than mixed CPU work,
                // so the bound is tighter. `docs/BENCHMARK-METHODOLOGY.md`
                // targets < 0.05 for a good run and 0.15 as the acceptable
                // ceiling; this is that ceiling.
                stability_cv_bound: 0.15,
            },
        }
    }
}

impl BenchmarkModule for MemoryBandwidth {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    fn estimated_duration_s(&self, params: &ModuleParams) -> u64 {
        let shapes: u64 = Access::ALL
            .iter()
            .map(|a| if a.has_multi_shape() { 2 } else { 1 })
            .sum();
        let reps = params.cpu_memory_rep_budget();
        // Plus roughly two repetitions per shape for calibration, and a
        // second per shape for allocating and first-touching the buffers.
        shapes
            .saturating_mul(reps + 2)
            .saturating_mul(params.target_rep_ms)
            .div_ceil(1000)
            + shapes
    }

    fn estimated_peak_memory_bytes(&self, params: &ModuleParams) -> u64 {
        Plan::for_machine(&params.facts, params.effective_threads()).peak_alloc_bytes
    }

    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        self.run_plan(params, reporter, None)
    }
}

impl MemoryBandwidth {
    fn run_plan(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
        diagnostic: Option<MemoryDiagnostic>,
    ) -> Result<ModuleOutput, ModuleError> {
        let control = Control {
            reporter,
            deadline: diagnostic.map(|_| Instant::now() + DIAGNOSTIC_LIMIT),
        };
        control.check()?;
        let threads = params.effective_threads();
        let plan = Plan::sized(&params.facts, threads, diagnostic.map(|d| d.bytes));
        // An explicit scan can extend beyond L2. The same conservative
        // three-buffer budget already covers the full requested footprint.
        #[cfg(feature = "cache-diagnostic")]
        let plan = match diagnostic {
            Some(d) if d.access.is_cache_resident() => Plan {
                cache_bytes: d.bytes,
                ..plan
            },
            _ => plan,
        };
        plan.validate()?;
        let seed = diagnostic.map_or(CORPUS_SEED, |d| d.seed);
        let mut trace = DiagnosticTrace::default();

        let mut metrics = Vec::new();
        let mut warnings = Vec::new();
        let mut calibration = serde_json::Map::new();
        let mut calibration_probes = serde_json::Map::new();
        let mut repetitions = Repetitions::cpu_memory(params, self.manifest.stability_cv_bound);

        if plan.llc_assumed || plan.l2_assumed {
            let warning = Warning {
                code: WarningCode::ValidationFailed,
                message: format!(
                    "Cache topology is incomplete. LLC assumed = {}, L2 assumed = {}. \
                     Buffer size alone does not establish DRAM residency.",
                    plan.llc_assumed, plan.l2_assumed
                ),
                metric_key: None,
            };
            reporter.warn(warning.clone());
            warnings.push(warning);
        }
        for (shape, working_set, contaminated) in [
            ("single", plan.single_bytes, plan.single_contaminated),
            (
                "multi",
                plan.multi_bytes.saturating_mul(plan.threads),
                plan.multi_contaminated,
            ),
        ] {
            #[cfg(feature = "cache-diagnostic")]
            if diagnostic.is_some_and(|d| d.access.is_cache_resident()) {
                // Neither streaming shape runs in a cache-only experiment.
                continue;
            }
            if !contaminated || diagnostic.is_some_and(|d| (shape == "single") != (d.threads == 1))
            {
                continue;
            }
            let warning = Warning {
                code: WarningCode::MemoryPressure,
                message: format!(
                    "The {shape} shape streams {working_set} bytes in aggregate. \
                     Its aggregate falls below {MIN_CREDIBLE_MULTIPLE}x LLC ({} bytes) \
                     or its worker slice falls below {MIN_CREDIBLE_MULTIPLE}x L2 ({} bytes). \
                     Cache effects may dominate this shape.",
                    plan.llc_bytes, plan.l2_bytes,
                ),
                metric_key: None,
            };
            reporter.warn(warning.clone());
            warnings.push(warning);
        }

        let total_units: f64 = if diagnostic.is_some() {
            1.0
        } else {
            Access::ALL
                .iter()
                .map(|a| if a.has_multi_shape() { 2.0 } else { 1.0 })
                .sum()
        };
        let mut completed_units = 0.0f64;

        for access in Access::ALL {
            let shapes: &[(&str, usize)] = if access.has_multi_shape() {
                &[(SINGLE, 1), (MULTI, 0)]
            } else {
                &[(SINGLE, 1)]
            };

            for (shape_name, shape_threads) in shapes {
                control.check()?;
                let shape_threads = if *shape_threads == 0 {
                    threads
                } else {
                    *shape_threads
                };
                if diagnostic.is_some_and(|d| {
                    d.access != access || (d.threads == 1) != (*shape_name == SINGLE)
                }) {
                    continue;
                }
                let metric_key = format!("{}.{shape_name}", access.key());
                let working_set = plan.bytes(access, shape_threads);

                // The controller runs the same calibration, profile and
                // accounting under both worker lifetime policies.
                let mut measure = |time: &mut dyn FnMut(u64) -> Result<Duration, ModuleError>| {
                    let (calibrated, timers) =
                        try_calibrate_confirmed(params.target_rep_ms, reporter, |passes| {
                            let elapsed = time(passes)?.as_secs_f64() * 1000.0;
                            if diagnostic.is_some() {
                                trace.probes.push(
                                    serde_json::json!({"passes": passes, "duration_ms": elapsed}),
                                );
                            }
                            Ok(elapsed)
                        })?;
                    calibration_probes.insert(metric_key.clone(), timers.into());
                    let passes = calibrated.max(diagnostic.map_or(1, |d| d.min_passes));
                    if diagnostic.is_some() {
                        trace.calibrated = Some(calibrated);
                    }
                    calibration.insert(
                        format!("{metric_key}.passes"),
                        serde_json::Value::from(passes),
                    );

                    repetitions.try_measure(
                        reporter,
                        &metric_key,
                        access.unit(),
                        completed_units,
                        total_units,
                        |rep| {
                            let elapsed = time(passes)?;
                            let observed =
                                observation(access, working_set, shape_threads, passes, elapsed)?;
                            if diagnostic.is_some() {
                                trace.samples.push(completed_sample(
                                    rep,
                                    params.warmup_reps,
                                    observed.0,
                                    observed.1,
                                ));
                            }
                            Ok(observed)
                        },
                    )
                };
                // Earlier shapes have released their buffers. Check again
                // before opening a team, never during calibration or timing.
                // Losing headroom must not silently change the working set.
                reporter.check_memory(access.preparation_bytes(working_set, shape_threads))?;
                control.check()?;
                let outcome = if diagnostic.is_some_and(|d| d.persistent_workers) {
                    persistent_pair(access, working_set, seed, &control, measure)
                } else {
                    let mut states =
                        prepare_states(access, working_set, shape_threads, seed, &control)?;
                    measure(&mut |passes| time_shape(access, &plan, &mut states, passes, &control))
                };
                let outcome = match (outcome, diagnostic) {
                    (Err(error), Some(d)) => {
                        let mut evidence =
                            trace.context(d, params.target_rep_ms, plan.budget_bytes);
                        evidence["completed_samples"] = serde_json::json!(trace.samples);
                        evidence["warnings"] = serde_json::json!(warnings);
                        return Err(error.with_evidence("diagnostic", evidence));
                    }
                    (other, _) => other?,
                };
                warnings.extend(outcome.warnings);

                let summary = summarize(&outcome.measured)
                    .ok_or_else(|| ModuleError::NoSamples(metric_key.clone()))?;

                if let Some(cv) = summary.cv {
                    if summary.is_unstable(self.manifest.stability_cv_bound) {
                        let warning = Warning {
                            code: WarningCode::HighVariance,
                            message: format!(
                                "`{metric_key}` had a CV of {:.1}%. CV and relative MAD \
                                 exceeded the {:.0}% stability bound.",
                                cv * 100.0,
                                self.manifest.stability_cv_bound * 100.0
                            ),
                            metric_key: Some(metric_key.clone()),
                        };
                        reporter.warn(warning.clone());
                        warnings.push(warning);
                    }
                }

                metrics.push(Metric {
                    label: format!("{} ({shape_name})", access.label()),
                    unit: access.unit().to_string(),
                    direction: access.direction(),
                    value: summary.median,
                    outliers: metric_outlier_indices(&outcome.samples, 3.5),
                    summary,
                    samples: outcome.samples,
                    key: metric_key,
                    measures_dispersion: false,
                    tail_quantile: false,
                });

                completed_units += 1.0;
            }
        }

        let mut context = serde_json::Map::new();
        if let Some(d) = diagnostic {
            context.insert(
                "diagnostic".into(),
                trace.context(d, params.target_rep_ms, plan.budget_bytes),
            );
        }
        context.insert("seed".into(), serde_json::Value::from(seed.to_string()));
        context.insert(
            "worker_seed_step".into(),
            serde_json::Value::from(WORKER_SEED_STEP),
        );
        context.insert(
            "latency_steps_per_pass".into(),
            serde_json::Value::from(LATENCY_STEPS_PER_PASS),
        );
        context.insert(
            "timing".into(),
            serde_json::Value::from("earliest_worker_start_to_latest_worker_end"),
        );
        context.insert("threads".into(), serde_json::Value::from(threads));
        context.insert("threads_fixed".into(), (params.threads > 0).into());
        context.insert("target_rep_ms".into(), params.target_rep_ms.into());
        context.insert("workload_version".into(), serde_json::Value::from(VERSION));
        context.insert(
            "build_target".into(),
            serde_json::Value::from(format!(
                "{}-{}",
                std::env::consts::ARCH,
                std::env::consts::OS
            )),
        );
        context.insert(
            "plan".into(),
            serde_json::json!({
                "single_bytes": plan.single_bytes,
                "multi_bytes_per_thread": plan.multi_bytes,
                "multi_bytes_aggregate": plan.multi_bytes.saturating_mul(plan.threads),
                "cache_bytes": plan.cache_bytes,
                "llc_bytes": plan.llc_bytes,
                "llc_assumed": plan.llc_assumed,
                "l2_bytes": plan.l2_bytes,
                "l2_assumed": plan.l2_assumed,
                "llc_multiple": LLC_MULTIPLE,
                "l2_multiple": L2_MULTIPLE,
                "single_contaminated": plan.single_contaminated,
                "multi_contaminated": plan.multi_contaminated,
                "peak_alloc_bytes": plan.peak_alloc_bytes,
                "budget_bytes": plan.budget_bytes,
                "evidence_reserve_bytes": params.facts.evidence_reserve_bytes,
                "memory_budget_fraction": MEMORY_BUDGET_FRACTION,
                "first_touch": "single_coordinator_multi_parallel_unpinned_workers",
            }),
        );
        context.insert(
            "numa_nodes".into(),
            match params.facts.numa_nodes {
                Some(nodes) => serde_json::Value::from(nodes),
                None => serde_json::Value::Null,
            },
        );
        context.insert("sampling".into(), repetitions.evidence());
        context.insert("calibration".into(), serde_json::Value::Object(calibration));
        context.insert("calibration_policy".into(), "confirm_threshold_v1".into());
        context.insert("calibration_probes".into(), calibration_probes.into());

        // The cache/DRAM cliff: how much faster the same scan is when it fits.
        if let Some(ratio) = cache_cliff(&metrics) {
            context.insert("cache_cliff".into(), serde_json::json!(ratio));
        }

        if let Some(nodes) = params.facts.numa_nodes.filter(|&nodes| nodes > 1) {
            let placement = if threads == 1 {
                "The coordinator prepared and measured all buffers."
            } else if diagnostic.is_some_and(|d| d.persistent_workers) {
                "The diagnostic reused the workers that prepared the buffers."
            } else {
                "Multi-worker shapes used separate preparation and measurement teams."
            };
            let warning = Warning {
                code: WarningCode::Informational,
                message: format!(
                    "The inventory reported {nodes} NUMA nodes. {placement} The workload did not \
                     pin workers or bind memory to nodes. Locality is unknown."
                ),
                metric_key: None,
            };
            reporter.warn(warning.clone());
            warnings.push(warning);
        }
        Ok(ModuleOutput {
            metrics,
            warnings,
            context,
        })
    }
}

/// `cache_read.single` divided by `sequential_read.single`.
///
/// The ratio a workload's performance falls by when its working set stops
/// fitting in cache. Reported as context rather than scored: it is a property
/// of the cache hierarchy, and a machine with a small L3 should not be punished
/// twice for it.
fn cache_cliff(metrics: &[Metric]) -> Option<f64> {
    let cached = metrics.iter().find(|m| m.key == "cache_read.single")?;
    let dram = metrics.iter().find(|m| m.key == "sequential_read.single")?;
    if dram.value > 0.0 {
        Some(cached.value / dram.value)
    } else {
        None
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::module::NullReporter;
    use darcbench_protocol::Profile;
    use std::collections::BTreeSet;

    fn control() -> Control<'static> {
        static REPORTER: std::sync::LazyLock<NullReporter> =
            std::sync::LazyLock::new(NullReporter::default);
        Control {
            reporter: &*REPORTER,
            deadline: None,
        }
    }

    /// Small, fast parameters that still exercise the full
    /// size -> allocate -> calibrate -> warm up -> measure -> summarise path.
    fn fast_params() -> ModuleParams {
        ModuleParams {
            warmup_reps: 1,
            measured_reps: 5,
            adaptive_cpu_memory: false,
            target_rep_ms: 25,
            threads: 2,
            // A small but realistic machine. `available_bytes` is deliberately
            // modest so the budget, not the ideal size, picks the working set:
            // it keeps the suite fast while still exercising the constrained
            // path that real shared instances take.
            facts: MachineFacts {
                last_level_cache_bytes: Some(512 << 10),
                l2_cache_bytes: Some(128 << 10),
                available_bytes: Some(128 << 20),
                evidence_reserve_bytes: 0,
                numa_nodes: Some(1),
                free_scratch_bytes: None,
            },
            scratch_dir: None,
            scratch_disks: Default::default(),
        }
    }

    #[test]
    fn module_id_constant_satisfies_the_grammar() {
        assert!(
            ModuleId::new(MODULE_ID).is_ok(),
            "MODULE_ID `{MODULE_ID}` violates the ModuleId grammar; the constructor would panic"
        );
    }

    #[test]
    fn preparation_peak_includes_both_maps_and_every_worker() {
        let bytes = 8 << 20;
        for (access, buffers) in [
            (Access::SequentialRead, 1),
            (Access::SequentialWrite, 1),
            (Access::SequentialCopy, 2),
            (Access::Triad, 3),
            (Access::RandomRead, 2),
            (Access::CacheRead, 1),
            (Access::LatencyRandom, 2),
        ] {
            for threads in [1, 2, 72] {
                assert_eq!(
                    access.preparation_bytes(bytes, threads),
                    bytes * buffers * threads as u64,
                    "{access:?}"
                );
            }
        }
    }

    #[test]
    fn the_next_shape_needs_a_fresh_memory_check_before_first_touch() {
        use std::sync::Mutex;
        #[derive(Default)]
        struct Pressure {
            peaks: Mutex<Vec<u64>>,
            samples: Mutex<Vec<String>>,
        }
        impl ModuleReporter for Pressure {
            fn sample(&self, key: &str, _: &str, _: u32, _: bool, _: f64, _: f64, _: f64) {
                self.samples.lock().unwrap().push(key.to_owned());
            }
            fn warn(&self, _: Warning) {}
            fn is_cancelled(&self) -> bool {
                false
            }
            fn check_memory(&self, peak_bytes: u64) -> Result<(), ModuleError> {
                let mut peaks = self.peaks.lock().unwrap();
                peaks.push(peak_bytes);
                if peaks.len() > 1 {
                    return Err(ModuleError::Precondition("lost headroom".into()));
                }
                Ok(())
            }
        }
        let mut params = fast_params();
        params.facts.available_bytes = Some(16 << 20);
        let plan = Plan::for_machine(&params.facts, params.effective_threads());
        let reporter = Pressure::default();
        let result = MemoryBandwidth::new().run(&params, &reporter);
        assert!(
            matches!(result, Err(ModuleError::Precondition(reason)) if reason == "lost headroom")
        );
        assert_eq!(
            *reporter.peaks.lock().unwrap(),
            [plan.single_bytes, plan.multi_bytes * 2]
        );
        let samples = reporter.samples.lock().unwrap();
        assert_eq!(samples.len(), 6);
        assert!(samples.iter().all(|key| key == "sequential_read.single"));
    }

    #[test]
    fn parallel_preparation_builds_distinct_worker_states() {
        let states =
            prepare_states(Access::RandomRead, 64 << 10, 3, CORPUS_SEED, &control()).unwrap();
        assert_eq!(states.len(), 3);
        assert!(states.iter().all(|state| !state.a.is_empty()));
        assert!(states.iter().all(|state| !state.permutation.is_empty()));
        assert_ne!(
            states[0].permutation, states[1].permutation,
            "worker seeds must not create identical random access streams"
        );
    }

    #[test]
    fn the_measured_window_covers_every_worker_without_join_time() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let windows = [(at(3), at(10)), (at(1), at(4)), (at(5), at(8))];
        assert_eq!(worker_span(&windows).unwrap(), Duration::from_millis(9));
        assert!(worker_span(&[]).is_err());
        assert!(worker_span(&[(at(2), at(1)), (at(1), at(3))]).is_err());
        let zero = worker_span(&[(at(10), at(10))]).unwrap();
        assert!(observation(Access::Triad, 4096, 2, 1, zero).is_err());
    }

    #[test]
    fn partial_launch_cancels_without_releasing_any_worker() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CancelOnSecondCheck(AtomicUsize);
        impl ModuleReporter for CancelOnSecondCheck {
            fn sample(&self, _: &str, _: &str, _: u32, _: bool, _: f64, _: f64, _: f64) {}
            fn warn(&self, _: Warning) {}
            fn is_cancelled(&self) -> bool {
                self.0.fetch_add(1, Ordering::SeqCst) > 0
            }
        }
        let reporter = CancelOnSecondCheck(AtomicUsize::new(0));
        let control = Control {
            reporter: &reporter,
            deadline: None,
        };
        let mut states = [WorkingSet::default(), WorkingSet::default()];
        let result = with_workers(&mut states, &control, |_, state| {
            state.cursor = 1;
            Ok(())
        });
        assert!(matches!(result, Err(ModuleError::Cancelled)));
        assert!(states.iter().all(|state| state.cursor == 0));
    }

    #[test]
    fn failure_in_one_worker_discards_the_batch_and_joins_peers() {
        let mut states = [WorkingSet::default(), WorkingSet::default()];
        let result = with_workers(&mut states, &control(), |index, state| {
            if index == 0 {
                return Err(ModuleError::Workload("injected".into()));
            }
            state.cursor = 1;
            Ok(())
        });
        assert!(matches!(result, Err(ModuleError::Workload(_))));
        assert_eq!(states[1].cursor, 1);
        assert!(reserved::<u64>(usize::MAX).is_err());
    }

    #[test]
    fn writes_touch_every_slot_and_change_between_consecutive_passes() {
        let run = |access, state: &mut WorkingSet| execute(access, state, 1, &control()).unwrap();
        let mut state = WorkingSet::prepare(Access::Triad, 4096, 0, &control()).unwrap();
        for value in [2, 3, 4] {
            run(Access::SequentialWrite, &mut state);
            assert!(state.a.iter().all(|v| *v == value));
        }
        for (i, value) in state.b.iter_mut().enumerate() {
            *value = i as u64;
        }
        run(Access::SequentialCopy, &mut state);
        assert_eq!(state.a, state.b);
        run(Access::Triad, &mut state);
        assert!(state
            .a
            .iter()
            .enumerate()
            .all(|(i, value)| *value == i as u64 + 9));
    }

    #[test]
    fn gather_counts_payload_and_chase_continues_the_chain() {
        let mut state = WorkingSet::prepare(Access::RandomRead, 4096, 123, &control()).unwrap();
        for (i, value) in state.a.iter_mut().enumerate() {
            *value = i as u64;
        }
        let sum = execute(Access::RandomRead, &mut state, 2, &control()).unwrap();
        assert_eq!(sum, 512 * 511);
        assert_eq!(Access::RandomRead.bytes_per_pass(4096), 4096.0);
        state.permutation = vec![1, 2, 3, 4, 5, 6, 0];
        for rep in 1..=3 {
            execute(Access::LatencyRandom, &mut state, 1, &control()).unwrap();
            assert_eq!(u64::from(state.cursor), LATENCY_STEPS_PER_PASS * rep % 7);
        }
    }

    #[test]
    fn deadline_and_incomplete_work_fail_before_a_sample() {
        let expired = Control {
            deadline: Some(Instant::now()),
            ..control()
        };
        assert!(prepare_states(Access::RandomRead, 4096, 1, 0, &expired).is_err());
        let plan = Plan::for_machine(&MachineFacts::default(), 1);
        let mut incomplete = [WorkingSet::default()];
        assert!(time_shape(Access::Triad, &plan, &mut incomplete, 1, &control()).is_err());
        incomplete[0].permutation = vec![1, 0];
        assert!(execute(Access::LatencyRandom, &mut incomplete[0], 2, &expired).is_err());
    }

    #[test]
    fn cancellation_checks_are_batched_for_short_scans_and_bounded_on_long_gathers() {
        assert_eq!(passes_per_check(Access::CacheRead, (128 << 10) / 8), 64);
        assert_eq!(passes_per_check(Access::SequentialCopy, (32 << 20) / 8), 1);
        assert_eq!(passes_per_check(Access::RandomRead, (1 << 20) / 8), 2);
        assert_eq!(passes_per_check(Access::LatencyRandom, 0), 1);
        let reporter = NullReporter::default();
        reporter.cancel();
        let cancelled = Control {
            reporter: &reporter,
            deadline: None,
        };
        // Exercise the worker body in isolation. The launch check normally
        // prevents this already-cancelled worker from starting at all.
        let mut cache = WorkingSet::prepare(Access::CacheRead, 4096, 1, &control()).unwrap();
        assert!(execute(Access::CacheRead, &mut cache, 16, &cancelled).is_ok());
        let mut gather = WorkingSet {
            a: vec![1],
            permutation: vec![0; GATHER_BATCH_ELEMENTS + 1],
            ..WorkingSet::default()
        };
        assert!(matches!(
            execute(Access::RandomRead, &mut gather, 1, &cancelled),
            Err(ModuleError::Cancelled)
        ));
    }

    #[test]
    fn memory_diagnostic_checks_budget_without_shrinking_the_requested_shape() {
        let diagnostic = MemoryDiagnostic::new("triad.multi", 256, 4, None).unwrap();
        assert_eq!(diagnostic.threads, 2);
        let insufficient = ((2 * 3 * 256 * BUDGET_DIVISOR) << 20) - 1;
        let result = MemoryBandwidth::new().characterise(
            Profile::Quick,
            diagnostic,
            insufficient,
            &NullReporter::default(),
        );
        assert!(matches!(result, Err(ModuleError::Precondition(_))));
        assert!(MemoryDiagnostic::new("latency_random.multi", 32, 1, None).is_err());
        assert!(MemoryDiagnostic::new("cache_read.single", 32, 1, None).is_err());
    }

    #[cfg(feature = "cache-diagnostic")]
    #[test]
    fn explicit_scans_use_the_requested_payload_and_preserve_memory_admission() {
        let module = MemoryBandwidth::new();
        let reporter = NullReporter::default();
        for (kib, workers) in [(32, 1), (384, 2), (512, 4), (2048, 8)] {
            let diagnostic = MemoryDiagnostic::cache_read(kib, workers).unwrap();
            let bytes = kib << 10;
            let required = bytes * workers * PEAK_BUFFERS * BUDGET_DIVISOR;
            assert!(matches!(
                module.characterise(Profile::Quick, diagnostic, required - 1, &reporter),
                Err(ModuleError::Precondition(_))
            ));
            assert!(diagnostic.with_persistent_workers().is_err());
            let mut params = ModuleParams::for_profile(Profile::Quick);
            params.target_rep_ms = 0; // One pass per repetition for this small fixture.
            params.facts.available_bytes = Some(required);
            params.threads = workers as usize;
            let result = module
                .run_plan(&params, &reporter, Some(diagnostic))
                .unwrap();
            assert_eq!(result.metrics.len(), 1);
            let metric = &result.metrics[0];
            let key = if workers == 1 {
                "cache_read.single"
            } else {
                "cache_read.multi"
            };
            assert_eq!(metric.key, key);
            assert_eq!(metric.samples.len(), 6);
            let context = &result.context;
            assert_eq!(context["threads"], workers);
            assert_eq!(context["plan"]["cache_bytes"], bytes);
            assert_eq!(context["diagnostic"]["working_set_source"], "explicit_kib");
            assert_eq!(context["diagnostic"]["cache_residency"], "unknown");
            assert_eq!(context["diagnostic"]["working_set_bytes_per_worker"], bytes);
            assert_eq!(context["diagnostic"]["effective_passes"], 1);
            assert!(result
                .warnings
                .iter()
                .all(|w| w.code != WarningCode::MemoryPressure));
            assert!(context.get("cache_cliff").is_none());
            for sample in &metric.samples {
                let mib = sample.value * sample.duration_ms / 1000.0;
                assert!((mib - (kib * workers) as f64 / 1024.0).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn interrupted_calibration_does_not_invent_a_final_pass_count() {
        let d = MemoryDiagnostic::new("triad.multi", 7, 4, None).unwrap();
        let mut trace = DiagnosticTrace::default();
        trace
            .probes
            .push(serde_json::json!({"passes":1,"duration_ms":11.0}));
        let context = trace.context(d, 200, 256 << 20);
        assert_eq!(context["probes"][0]["duration_ms"], 11.0);
        assert_eq!(context["min_passes"], 4);
        for key in ["calibrated_passes", "effective_passes"] {
            assert!(context.get(key).unwrap().is_null());
        }
    }

    #[test]
    fn interrupted_memory_diagnostics_keep_the_completed_prefix_and_the_stop_reason() {
        use std::sync::Mutex;
        #[derive(Default)]
        struct StopAfterThree(Mutex<Vec<(u32, bool, f64, f64)>>);
        impl ModuleReporter for StopAfterThree {
            fn sample(&self, _: &str, _: &str, rep: u32, warm: bool, v: f64, ms: f64, _: f64) {
                self.0.lock().unwrap().push((rep, warm, v, ms));
            }
            fn warn(&self, _: Warning) {}
            fn is_cancelled(&self) -> bool {
                self.0.lock().unwrap().len() >= 3
            }
        }
        for persistent in [false, true] {
            let mut d = MemoryDiagnostic::new("random_read.multi", 1, 2, Some(42)).unwrap();
            if persistent {
                d = d.with_persistent_workers().unwrap();
            }
            let mut params = fast_params();
            params.target_rep_ms = 0;
            let reporter = StopAfterThree::default();
            let result = MemoryBandwidth::new().run_plan(&params, &reporter, Some(d));
            let (error, context) = result.unwrap_err().into_parts();
            assert!(matches!(error, ModuleError::Cancelled));
            let trace = &context["diagnostic"];
            assert_eq!(trace["metric"], "random_read.multi");
            assert_eq!(trace["seed"], "42");
            assert_eq!(trace["persistent_workers"], persistent);
            assert_eq!(trace["effective_passes"], 2);
            assert_eq!(trace["time_limit_s"], 60);
            assert_eq!(trace["probes"][0]["passes"], 1);
            let retained = trace["completed_samples"].as_array().unwrap();
            assert_eq!(retained.len(), 3);
            for (row, &(index, warm, value, ms)) in
                retained.iter().zip(reporter.0.lock().unwrap().iter())
            {
                assert_eq!(row["warmup"], warm);
                assert_eq!(row["rep"], index.saturating_sub(1));
                assert_eq!(row["value"], value);
                assert_eq!(row["duration_ms"], ms);
            }
        }
    }

    #[test]
    fn persistent_pair_retains_every_probe_and_repetition() {
        let experiment = MemoryDiagnostic::new("sequential_copy.multi", 2, 2, Some(42))
            .unwrap()
            .with_persistent_workers()
            .unwrap();
        let mut params = ModuleParams::for_profile(Profile::Standard);
        params.target_rep_ms = 0;
        params.threads = 2;
        params.facts.available_bytes = Some(128 << 20);
        let output = MemoryBandwidth::new()
            .run_plan(&params, &NullReporter::default(), Some(experiment))
            .unwrap();
        let evidence = &output.context["diagnostic"];
        assert_eq!(evidence["persistent_workers"], true);
        assert_eq!(evidence["effective_passes"], 2);
        assert_eq!(evidence["probes"][0]["passes"], 1);
        let metric = &output.metrics[0];
        assert!(matches!(metric.summary.n, 7 | 14));
        assert_eq!(metric.samples.len(), metric.summary.n + 2);
        for s in &metric.samples {
            // 2 workers × 2 MiB × read and write × 2 passes.
            assert!((s.value * s.duration_ms / 1000.0 - 16.0).abs() < 1e-10);
        }
    }

    #[test]
    fn stopping_between_commands_joins_both_prepared_workers() {
        let reporter = NullReporter::default();
        let control = Control {
            reporter: &reporter,
            deadline: None,
        };
        let outcome: Result<(), _> =
            persistent_pair(Access::SequentialRead, 4096, 42, &control, |time| {
                time(1)?;
                Err(ModuleError::Cancelled)
            });
        assert!(matches!(outcome, Err(ModuleError::Cancelled)));
    }

    #[test]
    fn diagnostic_keeps_the_profile_schedule_and_changes_only_the_floor() {
        let module = MemoryBandwidth::new();
        let mut params = ModuleParams::for_profile(Profile::Quick);
        // A zero target makes calibration return one pass deterministically.
        // Only this tiny test fixture overrides the profile duration.
        params.target_rep_ms = 0;
        params.facts.available_bytes = Some(64 << 20);
        for (metric, threads, floor) in [("random_read.single", 1, 1), ("random_read.multi", 2, 2)]
        {
            let experiment = MemoryDiagnostic::new(metric, 1, floor, Some(42)).unwrap();
            params.threads = threads;
            let output = module
                .run_plan(&params, &NullReporter::default(), Some(experiment))
                .unwrap();
            assert_eq!(output.metrics.len(), 1);
            let observed = &output.metrics[0];
            assert_eq!(observed.key, metric);
            assert_eq!(observed.samples.len(), 6);
            assert_eq!(observed.samples.iter().filter(|s| s.warmup).count(), 1);
            assert_eq!(observed.summary.n, 5);
            assert_eq!(output.context["threads"], threads);
            assert_eq!(output.context["seed"], "42");
            let evidence = &output.context["diagnostic"];
            assert_eq!(evidence["calibrated_passes"], 1);
            assert_eq!(evidence["effective_passes"], floor);
            assert_eq!(evidence["probes"][0]["passes"], 1);
            assert_eq!(
                output.context["calibration"][format!("{metric}.passes")],
                floor
            );
            for sample in &observed.samples {
                let mib = sample.value * sample.duration_ms / 1000.0;
                assert!((mib - floor as f64 * threads as f64).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn manifest_is_well_formed() {
        let module = MemoryBandwidth::new();
        let m = module.manifest();
        let published: serde_json::Value = serde_json::from_str(include_str!(
            "../../../benchmarks/memory/memory.bandwidth.json"
        ))
        .unwrap();
        let compiled = serde_json::to_value(m).unwrap();
        for key in [
            "id",
            "version",
            "title",
            "purpose",
            "safety_class",
            "cleanup",
            "stability_cv_bound",
            "limitations",
            "validation",
            "comparability",
        ] {
            assert_eq!(published[key], compiled[key], "manifest mismatch in {key}");
        }
        assert_eq!(
            published["repetitions"]["kind"],
            compiled["repetition_policy"]
        );
        assert_eq!(m.id.as_str(), MODULE_ID);
        assert_eq!(m.version, VERSION);
        assert_eq!(
            m.max_bytes_written, 0,
            "memory.bandwidth must never write to disk"
        );
        assert_eq!(m.max_network_bytes, 0);
        assert_eq!(m.safety_class, SafetyClass::ComputeIntensive);
        assert!(!m.validation.is_empty());
        assert!(
            !m.limitations.is_empty(),
            "a module must disclose its limitations"
        );
        assert!(m.stability_cv_bound > 0.0);
    }

    #[test]
    fn metric_keys_are_unique_and_in_the_reference_alphabet() {
        let mut keys = Vec::new();
        for access in Access::ALL {
            keys.push(format!("{}.single", access.key()));
            if access.has_multi_shape() {
                keys.push(format!("{}.multi", access.key()));
            }
        }
        let unique: BTreeSet<&String> = keys.iter().collect();
        assert_eq!(keys.len(), unique.len(), "duplicate metric key");
        for access in Access::ALL {
            let key = access.key();
            let mut chars = key.chars();
            assert!(chars.next().is_some_and(|c| c.is_ascii_lowercase()));
            assert!(
                chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "`{key}` must match [a-z][a-z0-9_]*"
            );
        }
    }

    /// One full run, checked for shape: every metric present, every metric
    /// carrying its warm-ups and its measured repetitions, and the units and
    /// directions the scoring crate will rely on.
    #[test]
    fn a_full_run_produces_every_metric_with_the_declared_shape() {
        let module = MemoryBandwidth::new();
        let output = module
            .run(&fast_params(), &NullReporter::default())
            .expect("run");

        // 6 patterns x 2 shapes, plus latency single-only.
        assert_eq!(output.metrics.len(), 13);
        for metric in &output.metrics {
            assert!(
                metric.value > 0.0 && metric.value.is_finite(),
                "{} produced {}",
                metric.key,
                metric.value
            );
            assert_eq!(metric.summary.n, 5, "{} measured reps", metric.key);
            assert_eq!(metric.samples.len(), 6, "5 measured + 1 warm-up");
            assert_eq!(metric.samples.iter().filter(|s| s.warmup).count(), 1);

            // Latency is the one inverted metric. Getting this wrong would
            // rank the slowest machine first, so it is asserted per metric
            // rather than spot-checked.
            let (expected_direction, expected_unit) = if metric.key.starts_with("latency_") {
                (Direction::LowerIsBetter, "ns")
            } else {
                (Direction::HigherIsBetter, "MiB/s")
            };
            assert_eq!(metric.direction, expected_direction, "{}", metric.key);
            assert_eq!(metric.unit, expected_unit, "{}", metric.key);
        }

        let keys: Vec<&str> = output.metrics.iter().map(|m| m.key.as_str()).collect();
        for expected in [
            "sequential_read.single",
            "sequential_read.multi",
            "sequential_write.multi",
            "sequential_copy.single",
            "triad.multi",
            "random_read.single",
            "cache_read.single",
            "latency_random.single",
        ] {
            assert!(keys.contains(&expected), "missing `{expected}`");
        }
        assert!(
            !keys.contains(&"latency_random.multi"),
            "latency has no multi shape; a threaded latency figure measures contention"
        );
    }

    /// The measurements have to be physically plausible, and the sizing
    /// decision behind them has to be recorded.
    #[test]
    fn measurements_are_plausible_and_the_sizing_decision_is_recorded() {
        let module = MemoryBandwidth::new();
        let mut params = fast_params();
        // The constrained fixture fits in many shared last-level caches.
        // Exercise a 128 MiB stream when testing the optimized speed ratio.
        // Keep the same cache buffer, schedule, worker count and threshold.
        if !cfg!(debug_assertions) {
            params.facts.last_level_cache_bytes = Some(32 << 20);
            params.facts.available_bytes = Some(1536 << 20);
        }
        let output = module.run(&params, &NullReporter::default()).expect("run");

        // A latency of a fraction of a nanosecond would mean the chase never
        // left L1 - which is exactly the failure this module exists to avoid.
        let latency = output
            .metric_value("latency_random.single")
            .expect("latency metric");
        assert!(
            latency > 1.0,
            "a {latency:.2} ns dependent load is an L1 hit, not a random access"
        );
        assert!(
            latency < 10_000.0,
            "{latency:.0} ns per access is not a memory system"
        );

        let plan = &output.context["plan"];
        assert_eq!(plan["llc_assumed"], false);
        assert_eq!(plan["llc_multiple"], LLC_MULTIPLE);
        assert_eq!(plan["single_contaminated"], false);
        assert_eq!(plan["multi_contaminated"], false);
        let single = plan["single_bytes"].as_u64().expect("single");
        let multi = plan["multi_bytes_per_thread"].as_u64().expect("multi");
        let cache = plan["cache_bytes"].as_u64().expect("cache");
        assert!(
            cache < single && cache < multi,
            "the cache-resident set ({cache}) must be smaller than both DRAM sets \
             ({single} single, {multi} multi)"
        );
        assert_eq!(output.context["threads"], 2);
        assert_eq!(output.context["numa_nodes"], 1);
        assert!(output.context.contains_key("calibration"));

        let cliff = output.context["cache_cliff"].as_f64().expect("cliff");
        assert!(cliff > 0.0 && cliff.is_finite());
        let cached = output.metric_value("cache_read.single").expect("cached");
        let streamed = output
            .metric_value("sequential_read.single")
            .expect("streamed");
        assert_eq!(cliff.to_bits(), (cached / streamed).to_bits());

        // Whether a cache-resident scan actually *is* faster is a property of
        // the hardware that only shows through an optimised build: unoptimised,
        // both scans are bound by the generated code rather than by memory, and
        // the ratio means nothing. The suite refuses to assert on a number the
        // build cannot support - the same refusal `validate` makes when it
        // marks any debug-profile bundle incomparable.
        if cfg!(debug_assertions) {
            println!("skipping the cache-cliff assertion: debug build, cliff was {cliff:.2}x");
        } else {
            assert_eq!(single, 128 << 20);
            assert_eq!(cache, 64 << 10);
            assert!(
                cliff >= 1.0,
                "the cache scan ({cached:.1} MiB/s) was slower than the 128 MiB stream \
                 ({streamed:.1} MiB/s), ratio {cliff:.2}x"
            );
        }
    }

    #[test]
    fn cancellation_is_honoured_promptly() {
        let module = MemoryBandwidth::new();
        let reporter = NullReporter::default();
        reporter.cancel();
        let start = Instant::now();
        assert!(matches!(
            module.run(&fast_params(), &reporter),
            Err(ModuleError::Cancelled)
        ));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "cancellation took {:?}",
            start.elapsed()
        );
    }

    // --- sizing -----------------------------------------------------------

    fn facts(llc: u64, l2: u64, available: Option<u64>) -> MachineFacts {
        MachineFacts {
            last_level_cache_bytes: Some(llc),
            l2_cache_bytes: Some(l2),
            available_bytes: available,
            evidence_reserve_bytes: 0,
            numa_nodes: Some(1),
            free_scratch_bytes: None,
        }
    }

    #[test]
    fn fixed_granularity_cannot_override_the_available_budget() {
        let constrained = facts(32 << 20, 1 << 20, Some(8 << 20));
        let plan = Plan::for_machine(&constrained, 256);
        assert_eq!(plan.budget_bytes, 2 << 20);
        assert_eq!(plan.peak_alloc_bytes, 3 << 20);
        assert!(plan.validate().is_err());
        assert!(Plan::for_machine(&facts(1, 1, Some(0)), 1)
            .validate()
            .is_err());
        let wide = Plan::for_machine(&MachineFacts::default(), 4096);
        assert!(wide.peak_alloc_bytes <= 384 << 20);
        for threads in [0, 1, 2, 256, 4096] {
            let minimum = Plan::minimum_available_bytes(threads);
            assert_eq!(minimum, threads.max(1) as u64 * 48 * 1024);
            let make =
                |available| Plan::for_machine(&facts(32 << 20, 1 << 20, Some(available)), threads);
            assert!(make(minimum - 1).validate().is_err());
            assert!(make(minimum).validate().is_ok());
        }
    }

    #[test]
    fn a_small_private_slice_is_flagged_even_if_the_aggregate_exceeds_llc() {
        let plan = Plan::for_machine(&facts(16 << 20, 1 << 20, Some(512 << 20)), 64);
        assert!(plan.multi_bytes * plan.threads > 2 * plan.llc_bytes);
        assert!(plan.multi_bytes < plan.l2_bytes);
        assert!(plan.multi_contaminated);
    }

    #[test]
    fn single_worker_reports_the_buffer_it_really_uses_and_records_fallbacks() {
        let plan = Plan::for_machine(&facts(1 << 20, 256 << 10, Some(4 << 30)), 1);
        assert_eq!(plan.multi_bytes, plan.bytes(Access::SequentialRead, 1));
        assert_eq!(plan.single_bytes, 32 << 20);
        let absent = Plan::for_machine(&facts(0, 0, None), 1);
        assert!(absent.llc_assumed && absent.l2_assumed);
    }

    #[test]
    fn the_single_threaded_working_set_exceeds_cache_by_the_documented_multiple() {
        let plan = Plan::for_machine(&facts(32 << 20, 1 << 20, Some(64u64 << 30)), 8);
        assert!(
            plan.single_bytes >= (32 << 20) * LLC_MULTIPLE,
            "{} bytes against a 32 MiB cache",
            plan.single_bytes
        );
        assert!(!plan.single_contaminated);
        assert!(!plan.multi_contaminated);
        assert!(!plan.llc_assumed);
    }

    /// The multiple applies to what a shape actually streams.
    ///
    /// Regression: the working set was sized per thread for both shapes, so a
    /// large server needed threads x 4 x LLC of buffers to satisfy the rule.
    /// The memory budget cut that down and the run was then flagged
    /// cache-contaminated - meaning the big dedicated servers DARCBench exists
    /// to measure were exactly the ones reported as unmeasurable.
    #[test]
    fn a_wide_server_with_a_large_cache_is_measurable() {
        // 64 threads, 256 MiB L3, 256 GiB of memory: a current EPYC host.
        let plan = Plan::for_machine(&facts(256 << 20, 1 << 20, Some(256u64 << 30)), 64);

        assert!(
            !plan.multi_contaminated,
            "aggregate working set was {} MiB against a {} MiB cache",
            (plan.multi_bytes * plan.threads) >> 20,
            plan.llc_bytes >> 20
        );
        assert!(
            plan.multi_bytes * plan.threads >= plan.llc_bytes * MIN_CREDIBLE_MULTIPLE,
            "the aggregate stream must exceed cache"
        );
        // ...and no thread's slice may fit inside its own private L2.
        assert!(
            plan.multi_bytes >= (1 << 20) * L2_MULTIPLE,
            "per-thread slice of {} bytes would sit in L2",
            plan.multi_bytes
        );
        assert!(
            plan.peak_alloc_bytes as f64 <= (256u64 << 30) as f64 * MEMORY_BUDGET_FRACTION,
            "peak allocation {} exceeds the budget",
            plan.peak_alloc_bytes
        );
    }

    /// The budget must win over the ideal working set. A benchmark that pushes
    /// a live host into swap is an outage, and the number it produces describes
    /// the swap device.
    #[test]
    fn a_constrained_machine_gets_a_smaller_working_set_not_swap() {
        let plan = Plan::for_machine(&facts(32 << 20, 1 << 20, Some(512 << 20)), 16);
        assert!(
            plan.peak_alloc_bytes as f64 <= (512u64 << 20) as f64 * MEMORY_BUDGET_FRACTION,
            "peak allocation {} exceeds the budget",
            plan.peak_alloc_bytes
        );
        assert!(
            plan.single_contaminated,
            "a single-threaded working set this far below cache must be flagged, not published \
             as DRAM"
        );
    }

    #[test]
    fn the_ceiling_bounds_a_host_that_reports_an_absurd_cache() {
        // Some hypervisors report the whole host's L3 to a small guest.
        let plan = Plan::for_machine(&facts(2 << 30, 1 << 20, Some(64u64 << 30)), 4);
        assert_eq!(plan.single_bytes, MAX_WORKING_SET);
        assert!(plan.multi_bytes <= MAX_WORKING_SET);
        // The honest consequence: against a claimed 2 GiB cache neither shape
        // can prove it reached DRAM, and both say so.
        assert!(plan.single_contaminated);
    }

    #[test]
    fn unknown_available_memory_is_treated_as_constrained_not_unlimited() {
        let unknown = Plan::for_machine(&facts(32 << 20, 1 << 20, None), 8);
        let generous = Plan::for_machine(&facts(32 << 20, 1 << 20, Some(64u64 << 30)), 8);
        assert!(
            unknown.peak_alloc_bytes <= generous.peak_alloc_bytes,
            "not knowing how much memory is free must never buy a larger allocation"
        );
    }

    #[test]
    fn a_host_with_no_cache_topology_falls_back_and_says_so() {
        let plan = Plan::for_machine(
            &MachineFacts {
                available_bytes: Some(64u64 << 30),
                ..Default::default()
            },
            4,
        );
        assert!(plan.llc_assumed, "the fallback must be recorded");
        assert_eq!(plan.llc_bytes, FALLBACK_LLC_BYTES);
        assert!(!plan.single_contaminated);
    }

    #[test]
    fn every_working_set_is_page_aligned_and_non_empty() {
        for threads in [1usize, 3, 64, 256] {
            for available in [None, Some(16 << 20), Some(64 << 20), Some(256u64 << 30)] {
                let plan = Plan::for_machine(&facts(16 << 20, 512 << 10, available), threads);
                for (name, bytes) in [
                    ("single", plan.single_bytes),
                    ("multi", plan.multi_bytes),
                    ("cache", plan.cache_bytes),
                ] {
                    assert!(
                        bytes >= 4096,
                        "{threads} threads, {name}: {bytes} too small"
                    );
                    assert_eq!(
                        bytes % 4096,
                        0,
                        "{threads} threads, {name}: not page aligned"
                    );
                }
                assert!(plan.cache_bytes <= plan.single_bytes);
                assert!(plan.cache_bytes <= plan.multi_bytes);
                assert!(plan.bytes(Access::SequentialRead, 1) > 0);
                assert!(plan.bytes(Access::SequentialRead, threads) > 0);
                assert!(plan.bytes(Access::CacheRead, threads) > 0);
            }
        }
    }

    #[test]
    fn the_cache_resident_set_is_the_same_size_in_both_shapes() {
        let plan = Plan::for_machine(&facts(32 << 20, 1 << 20, Some(64u64 << 30)), 8);
        assert_eq!(
            plan.bytes(Access::CacheRead, 1),
            plan.bytes(Access::CacheRead, 8),
            "the cache-resident scan must measure the same working set in both shapes"
        );
    }

    // --- permutation ------------------------------------------------------

    /// A pointer chase is only a latency measurement if it visits everything.
    ///
    /// A Fisher-Yates shuffle can produce several short cycles; a chase that
    /// falls into one would stay in cache and report a latency several times
    /// better than the machine can deliver. Sattolo guarantees one full cycle.
    #[test]
    fn the_permutation_is_a_single_full_length_cycle() {
        for len in [2usize, 3, 17, 1024] {
            let next = permutation(len, CORPUS_SEED, &control()).unwrap();
            assert_eq!(next.len(), len);

            let mut visited = vec![false; len];
            let mut cursor = 0u32;
            for _ in 0..len {
                assert!(
                    !visited[cursor as usize],
                    "len {len}: revisited slot {cursor} before the cycle closed"
                );
                visited[cursor as usize] = true;
                cursor = next[cursor as usize];
            }
            assert_eq!(cursor, 0, "len {len}: the cycle must close on its start");
            assert!(
                visited.iter().all(|v| *v),
                "len {len}: not every slot visited"
            );
        }
    }

    #[test]
    fn the_permutation_is_deterministic_but_differs_per_seed() {
        let cycle = |len, seed| permutation(len, seed, &control()).unwrap();
        assert_eq!(cycle(256, 7), cycle(256, 7));
        assert_ne!(cycle(256, 7), cycle(256, 8));
        // Degenerate lengths must not panic.
        assert_eq!(cycle(0, 1), Vec::<u32>::new());
        assert_eq!(cycle(1, 1), vec![0u32]);
    }

    #[test]
    fn traffic_accounting_follows_the_stream_convention() {
        let bytes = 8192;
        let one_way = Access::SequentialRead.bytes_per_pass(bytes);
        assert_eq!(one_way, 8192.0);
        assert_eq!(Access::SequentialCopy.bytes_per_pass(bytes), one_way * 2.0);
        assert_eq!(Access::Triad.bytes_per_pass(bytes), one_way * 3.0);
    }

    /// The chase must span the whole working set it was given.
    ///
    /// Regression: the permutation was sized as though its entries were 8 bytes
    /// wide like the payload buffers, but it is a `u32` array - so the chase
    /// covered half the intended working set. On a machine with a large
    /// last-level cache that is enough for it to partly fit, and the reported
    /// latency would be one the hardware cannot actually deliver.
    #[test]
    fn the_pointer_chase_spans_its_whole_working_set() {
        let bytes = 8 << 20;
        let entries = Access::LatencyRandom.permutation_entries(bytes);
        assert_eq!(
            entries as u64 * INDEX_BYTES,
            bytes,
            "the chase must walk the full working set, not half of it"
        );

        let state =
            WorkingSet::prepare(Access::LatencyRandom, bytes, CORPUS_SEED, &control()).unwrap();
        // The chase is chunked: a pass is a fixed number of dependent loads,
        // not a full traversal, so it can be calibrated to a repetition target.
        assert_eq!(state.permutation.len(), entries);
        let elapsed = Duration::from_nanos(2 * LATENCY_STEPS_PER_PASS * 100);
        let sample = observation(Access::LatencyRandom, bytes, 1, 2, elapsed).unwrap();
        assert!((sample.0 - 100.0).abs() < 1e-9);
        assert!(
            (entries as u64) > LATENCY_STEPS_PER_PASS,
            "the cycle must be far longer than one chunk, or the chase would \
             re-walk lines it just pulled into cache"
        );
        assert!(
            state.a.is_empty() && state.b.is_empty() && state.c.is_empty(),
            "the chase reads no payload buffer, so allocating one is working set \
             paid for and never touched"
        );

        // The gather does index a payload buffer, one entry per element.
        let gather =
            WorkingSet::prepare(Access::RandomRead, bytes, CORPUS_SEED, &control()).unwrap();
        assert_eq!(gather.a.len(), (bytes / ELEM) as usize);
        assert_eq!(gather.permutation.len(), gather.a.len());
    }

    #[test]
    fn estimated_duration_is_not_optimistic() {
        let module = MemoryBandwidth::new();
        let params = ModuleParams::for_profile(Profile::Quick);
        assert!(module.estimated_duration_s(&params) > 0);
        // 13 shapes x (1 warmup + 5 measured + 2 calibration) x 200 ms, plus a
        // second per shape for allocation and first touch.
        assert_eq!(
            module.estimated_duration_s(&params),
            (13 * 8 * 200_u64).div_ceil(1000) + 13
        );
    }
}
