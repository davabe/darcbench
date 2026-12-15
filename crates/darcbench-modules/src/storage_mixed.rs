//! `storage.mixed` - the Phase 2 storage module.
//!
//! # What it measures
//!
//! | Metric | Unit | What it predicts |
//! |---|---|---|
//! | `sequential_read.qd1` | MiB/s | Streaming a large file: backups, media, log shipping |
//! | `sequential_write.qd1` | MiB/s | Bulk ingest, restores, image writes |
//! | `random_read_4k.qd1` | IOPS | One request at a time: an index probe with nothing to overlap it |
//! | `random_read_4k.qd16` | IOPS | A busy server with many requests in flight |
//! | `random_write_4k.qd1` | IOPS | Synchronous small writes |
//! | `random_write_4k.qd16` | IOPS | Concurrent small writes |
//! | `random_mixed_4k.qd16` | IOPS | 70/30 read/write, the shape a database under load actually makes |
//! | `latency_read_4k.p99` | ms | The slow 1% of reads - what a user notices |
//! | `latency_write_4k.p99` | ms | The slow 1% of writes |
//! | `latency_fsync.mean` | ms | Mean time per random write and data sync, including loop overhead |
//!
//! The historical QD labels denote one or sixteen synchronous jobs. A worker
//! can issue at most one call at once. Device depth is unobserved.
//!
//! # Why this is a native implementation and not an fio adapter
//!
//! `docs/ROADMAP.md` lists "fio adapter" against this deliverable, and fio's
//! *methodology* is what this module follows: `direct=1` to bypass the page
//! cache, a warm-up before recording, realistic queue depths. What it does not
//! do is shell out to fio, because the product bible makes a single static
//! binary a hard requirement - `scp` it to a server and run it, no package
//! manager. A storage module that only worked where fio happened to be
//! installed would leave the Storage category empty on most hosts, and every
//! run `Partial` - which is the exact condition Phase 2 exists to escape. An
//! fio adapter remains worth adding later as a cross-check and as a route to
//! io_uring-quality queue depths; it is an enrichment, not the foundation.
//!
//! # Safety
//!
//! This is the first module that writes, so the rules in
//! `docs/BENCHMARK-METHODOLOGY.md` are enforced mechanically rather than by
//! convention:
//!
//! * **Regular files only, never a block device.** The module creates one
//!   fixed name under the agent's private scratch descriptor. It requires
//!   `O_EXCL` and `O_NOFOLLOW` and checks file type before writing.
//! * **Only under the DARCBench state directory.** The module has no other
//!   path and constructs none.
//! * **Bounded by free space.** The fixture is a fraction of what is actually
//!   free, and unknown free space is treated as unsafe rather than unlimited.
//! * **Cleanup before filling.** The exclusive file is unlinked while empty.
//!   The same descriptor serves every phase and is closed on exit.

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use darcbench_protocol::metrics::{Direction, Metric, MetricSample, Warning, WarningCode};
use darcbench_protocol::stats::{metric_outlier_indices, outlier_indices, summarize};
use darcbench_protocol::ModuleId;

use crate::harness::{calibrate_with, try_time_reps};
use crate::module::{
    BenchmarkModule, ModuleError, ModuleManifest, ModuleOutput, ModuleParams, ModuleReporter,
    RepetitionPolicy, SafetyClass,
};
use crate::workloads::{SplitMix64, CORPUS_SEED};
use darcbench_inventory::storage::{memory_filesystem, target::ScratchMount, StorageInfo};

/// Workload-definition version. Major bump = results are not comparable.
pub const VERSION: &str = "3.1.3";

/// The module's identifier, validated against the [`ModuleId`] grammar by a
/// unit test in this file.
pub const MODULE_ID: &str = "storage.mixed";

/// The one and only file name this module ever creates. A compile-time
/// constant, appended to an already-validated directory: there is no string
/// from any caller anywhere in the path.
const FIXTURE_NAME: &str = "storage-mixed.fixture";

/// Alignment for `O_DIRECT`, which requires the buffer address, the file offset
/// and the transfer length to be multiples of the logical block size. 4096
/// satisfies every device DARCBench targets; 512-byte-sector devices accept it
/// too, since it is a multiple of their requirement.
const ALIGN: usize = 4096;

/// Small-I/O block size. 4 KiB is the unit databases, filesystems and page
/// caches all work in, so it is the size whose latency a real workload feels.
const SMALL_BLOCK: usize = 4096;

/// Large-I/O block size for the streaming workloads.
const LARGE_BLOCK: usize = 1 << 20;

/// Preferred fixture size. Large enough that random offsets span a meaningful
/// range of the device rather than one flash die.
const PREFERRED_FIXTURE_BYTES: u64 = 2 << 30;

/// Smallest fixture that still means anything. Below this the offsets are so
/// clustered that the result describes a cache, not a device.
const MIN_FIXTURE_BYTES: u64 = 64 << 20;

/// Share of free space the fixture may occupy.
///
/// The agent's preflight already refuses a run that would not leave a 2 GiB
/// margin; this is the module declining to be the reason a disk fills up even
/// when preflight said yes.
const FREE_SPACE_DIVISOR: u64 = 8;

/// Queue depth for the concurrent shapes.
const DEEP_QUEUE: usize = 16;

/// Read share of the mixed workload. 70/30 is the conventional OLTP-ish mix and
/// is what makes this metric different from running the two separately: a
/// device's read path and write path contend.
const MIXED_READ_SHARE: u64 = 70;

/// Keep the v2 preflight envelope and enforce it per module pass.
const ASSUMED_WRITE_MIB_S: u64 = 600;
const FREE_MARGIN: u64 = crate::MIN_FREE_BYTES;

// ---------------------------------------------------------------------------
// Access patterns
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    SequentialRead,
    SequentialWrite,
    RandomRead,
    RandomWrite,
    RandomMixed,
    Fsync,
}

impl Access {
    fn writes(self) -> bool {
        matches!(
            self,
            Self::SequentialWrite | Self::RandomWrite | Self::RandomMixed | Self::Fsync
        )
    }

    fn block_bytes(self) -> usize {
        match self {
            Self::SequentialRead | Self::SequentialWrite => LARGE_BLOCK,
            _ => SMALL_BLOCK,
        }
    }
}

/// One measured workload: an access pattern at a stated queue depth.
struct Workload {
    access: Access,
    queue_depth: usize,
    /// Primary metric key.
    key: &'static str,
    unit: &'static str,
    direction: Direction,
    label: &'static str,
    /// Secondary tail-latency metric derived from the same repetitions.
    ///
    /// Only the QD1 shapes carry one: at depth 16 a per-operation latency is
    /// dominated by queueing behind the other fifteen, which is a real effect
    /// but not the device's response time. Reporting it under a name that says
    /// "latency" would invite exactly the wrong reading.
    latency_key: Option<&'static str>,
}

const TAIL_UNIT: &str = "ms";
const TAIL_DIRECTION: Direction = Direction::LowerIsBetter;

#[cfg(test)]
pub(crate) fn metric_specs() -> Vec<crate::registry::MetricSpec> {
    use crate::registry::MetricSpec;
    let mut metrics = Vec::new();
    for workload in WORKLOADS {
        metrics.push(MetricSpec {
            key: workload.key,
            unit: workload.unit,
            direction: workload.direction,
        });
        if let Some(key) = workload.latency_key {
            metrics.push(MetricSpec {
                key,
                unit: TAIL_UNIT,
                direction: TAIL_DIRECTION,
            });
        }
    }
    metrics
}

const WORKLOADS: &[Workload] = &[
    Workload {
        access: Access::SequentialRead,
        queue_depth: 1,
        key: "sequential_read.qd1",
        unit: "MiB/s",
        direction: Direction::HigherIsBetter,
        label: "Sequential read",
        latency_key: None,
    },
    Workload {
        access: Access::SequentialWrite,
        queue_depth: 1,
        key: "sequential_write.qd1",
        unit: "MiB/s",
        direction: Direction::HigherIsBetter,
        label: "Sequential write",
        latency_key: None,
    },
    Workload {
        access: Access::RandomRead,
        queue_depth: 1,
        key: "random_read_4k.qd1",
        unit: "IOPS",
        direction: Direction::HigherIsBetter,
        label: "Random 4K read (QD1)",
        latency_key: Some("latency_read_4k.p99"),
    },
    Workload {
        access: Access::RandomRead,
        queue_depth: DEEP_QUEUE,
        key: "random_read_4k.qd16",
        unit: "IOPS",
        direction: Direction::HigherIsBetter,
        label: "Random 4K read (QD16)",
        latency_key: None,
    },
    Workload {
        access: Access::RandomWrite,
        queue_depth: 1,
        key: "random_write_4k.qd1",
        unit: "IOPS",
        direction: Direction::HigherIsBetter,
        label: "Random 4K write (QD1)",
        latency_key: Some("latency_write_4k.p99"),
    },
    Workload {
        access: Access::RandomWrite,
        queue_depth: DEEP_QUEUE,
        key: "random_write_4k.qd16",
        unit: "IOPS",
        direction: Direction::HigherIsBetter,
        label: "Random 4K write (QD16)",
        latency_key: None,
    },
    Workload {
        access: Access::RandomMixed,
        queue_depth: DEEP_QUEUE,
        key: "random_mixed_4k.qd16",
        unit: "IOPS",
        direction: Direction::HigherIsBetter,
        label: "Random 4K mixed 70/30 (QD16)",
        latency_key: None,
    },
    Workload {
        access: Access::Fsync,
        queue_depth: 1,
        key: "latency_fsync.mean",
        unit: "ms",
        direction: Direction::LowerIsBetter,
        label: "4 KiB random write + data sync (mean per pair)",
        latency_key: None,
    },
];

/// Tail-latency percentile reported by the QD1 shapes.
const TAIL_PERCENTILE: f64 = 99.0;

/// Fewest latency samples a percentile is reported from. Below this a "p99" is
/// one or two observations wearing a statistical name.
const MIN_LATENCY_SAMPLES: usize = 100;

// ---------------------------------------------------------------------------
// Aligned buffer
// ---------------------------------------------------------------------------

/// A buffer whose start address is aligned to [`ALIGN`].
///
/// `O_DIRECT` rejects an unaligned user buffer with `EINVAL`. The workspace
/// forbids `unsafe_code`, so there is no allocator call available to request
/// alignment directly: over-allocating and taking an aligned subslice is the
/// portable way to get there, and costs one extra page per buffer.
struct AlignedBuffer {
    storage: Vec<u8>,
    offset: usize,
    len: usize,
}

impl AlignedBuffer {
    fn new(len: usize, fill: u8) -> Self {
        let storage = vec![fill; len + ALIGN];
        // Reading the address as an integer is safe; nothing is dereferenced,
        // and the allocation is never resized afterwards so it cannot move.
        let addr = storage.as_ptr() as usize;
        let offset = (ALIGN - (addr % ALIGN)) % ALIGN;
        Self {
            storage,
            offset,
            len,
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.len]
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.storage[self.offset..self.offset + self.len]
    }

    /// True when the usable slice really starts on an [`ALIGN`] boundary.
    fn is_aligned(&self) -> bool {
        (self.as_slice().as_ptr() as usize).is_multiple_of(ALIGN)
    }
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

/// Ownership is by descriptor only. Neither cleanup nor a later change of
/// access mode ever looks up the filename again.
struct Fixture {
    file: File,
    bytes: u64,
    direct: bool,
    memory_filesystem: Option<&'static str>,
    mount: Option<ScratchMount>,
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "storage module cancelled")
}

fn check_cancelled(reporter: &dyn ModuleReporter) -> io::Result<()> {
    if reporter.is_cancelled() {
        return Err(interrupted());
    }
    Ok(())
}

impl Fixture {
    fn create(scratch: &Path, bytes: u64, reporter: &dyn ModuleReporter) -> io::Result<Self> {
        use rustix::fs::{open, openat, unlinkat, AtFlags, Mode, OFlags};
        use std::path::Component;
        check_cancelled(reporter)?;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid private scratch directory or fixture size",
            )
        };
        if !scratch.is_absolute()
            || scratch.file_name().is_none()
            || bytes < SMALL_BLOCK as u64
            || !bytes.is_multiple_of(SMALL_BLOCK as u64)
            || bytes > PREFERRED_FIXTURE_BYTES
        {
            return Err(invalid());
        }
        // The agent already owns the path. Pin the directory and refuse
        // links anywhere in the walk, including the final component.
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = File::from(open("/", flags, Mode::empty())?);
        for component in scratch.components() {
            match component {
                Component::RootDir => continue,
                Component::Normal(name) => {
                    dir = File::from(openat(&dir, name, flags, Mode::empty())?)
                }
                _ => return Err(invalid()),
            }
        }
        let metadata = dir.metadata()?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
            return Err(invalid());
        }
        let file = File::from(openat(
            &dir,
            FIXTURE_NAME,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        // A pre-existing regular file, link or stale fixture is not ours.
        // Remove only the new, still empty name, before the expensive fill.
        unlinkat(&dir, FIXTURE_NAME, AtFlags::empty())?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 0 {
            return Err(io::Error::other(
                "storage fixture is not an unlinked regular file",
            ));
        }
        // Recheck the actual filesystem after preflight and before filling.
        let stat = rustix::fs::fstatvfs(&file)?;
        let available = stat.f_bavail.checked_mul(stat.f_frsize);
        if !fits_space(bytes, available) {
            return Err(io::Error::other(
                "insufficient scratch space for storage fixture and safety margin",
            ));
        }
        // A tmpfs capacity is a filesystem quota, independent of available
        // process memory. Check the open file and live headroom before writing.
        let memory_filesystem = memory_filesystem(rustix::fs::fstatfs(&file)?.f_type as u32);
        if memory_filesystem.is_some() {
            require_fixture_memory(bytes, darcbench_inventory::platform::available_memory_now())?;
        }
        let mount = ScratchMount::observe(&file);
        let expected = fill(&file, bytes, reporter)?;
        check_cancelled(reporter)?;
        if file.metadata()?.len() != bytes {
            return Err(io::Error::other("wrong storage fixture length"));
        }
        let direct = enable_direct(&file)?;
        verify_edges(&file, bytes, &expected)?;
        Ok(Self {
            file,
            bytes,
            direct,
            memory_filesystem,
            mount,
        })
    }

    fn stable_mount(&self) -> Option<ScratchMount> {
        let initial = self.mount.as_ref()?;
        let current = ScratchMount::observe(&self.file)?;
        stable_mount(initial, &current, self.memory_filesystem)?;
        Some(bind_extent(current, self.bytes))
    }
}

fn bind_to_inventory(mount: ScratchMount, params: &ModuleParams) -> ScratchMount {
    let devices = params
        .scratch_disks
        .iter()
        .map(|(name, bytes)| (name.as_str(), *bytes));
    if mount.matches_inventory(devices) {
        mount
    } else {
        mount.without_device()
    }
}

fn bind_extent(mount: ScratchMount, bytes: u64) -> ScratchMount {
    if fits_space(bytes, mount.extent_bytes()) {
        mount
    } else {
        mount.without_device()
    }
}

fn stable_mount<'a>(
    initial: &'a ScratchMount,
    current: &ScratchMount,
    memory: Option<&str>,
) -> Option<&'a ScratchMount> {
    let fs = initial.filesystem.as_str();
    let ram = matches!(fs, "tmpfs" | "ramfs" | "hugetlbfs");
    (initial == current && memory == ram.then_some(fs)).then_some(initial)
}

/// Only unsupported direct I/O can trigger a buffered fallback. A failed
/// read or a short probe must never be hidden by retrying through the cache.
fn enable_direct(file: &File) -> io::Result<bool> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let previous = fcntl_getfl(file)?;
    let probe = || -> io::Result<()> {
        fcntl_setfl(file, previous | OFlags::DIRECT)?;
        if !fcntl_getfl(file)?.contains(OFlags::DIRECT) {
            return Err(rustix::io::Errno::OPNOTSUPP.into());
        }
        let mut block = AlignedBuffer::new(SMALL_BLOCK, 0);
        probe_direct_read(|| file.read_at(block.as_mut_slice(), 0))
    };
    match probe() {
        Ok(()) => Ok(true),
        Err(error)
            if [rustix::io::Errno::INVAL, rustix::io::Errno::OPNOTSUPP]
                .iter()
                .any(|errno| error.raw_os_error() == Some(errno.raw_os_error())) =>
        {
            fcntl_setfl(file, previous)?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// A partial direct read can make the remaining address or offset unaligned.
/// Retrying that suffix could turn a short read into a misleading EINVAL.
fn probe_direct_read(mut read: impl FnMut() -> io::Result<usize>) -> io::Result<()> {
    loop {
        match read() {
            Ok(SMALL_BLOCK) => return Ok(()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short direct I/O probe",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn verify_edges(file: &File, bytes: u64, expected: &[u8]) -> io::Result<()> {
    let mut block = AlignedBuffer::new(SMALL_BLOCK, 0);
    for (offset, data) in [
        (0, &expected[..SMALL_BLOCK]),
        (bytes - SMALL_BLOCK as u64, &expected[SMALL_BLOCK..]),
    ] {
        file.read_exact_at(block.as_mut_slice(), offset)?;
        if block.as_slice() != data {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "storage fixture verification failed",
            ));
        }
    }
    Ok(())
}

/// Fills a buffer with deterministic high-entropy bytes.
fn fill_random(buffer: &mut [u8], rng: &mut SplitMix64) {
    for chunk in buffer.chunks_mut(8) {
        let value = rng.next_u64().to_le_bytes();
        chunk.copy_from_slice(&value[..chunk.len()]);
    }
}

/// Makes every deduplication-sized region distinct for one measured write.
///
/// The random base defeats compression. Stamping every 4 KiB region defeats
/// block-level deduplication without generating a whole new MiB inside the
/// timed I/O path. The stamp is prepared before the per-operation latency
/// clock starts; aggregate throughput still honestly includes its small CPU
/// cost.
fn stamp_write(buffer: &mut [u8], seed: u64, generation: u64, offset: u64) {
    for (page, chunk) in buffer.chunks_mut(SMALL_BLOCK).enumerate() {
        let mut rng = SplitMix64::new(
            seed ^ generation.wrapping_mul(0xD6E8_FEB8_6659_FD93)
                ^ offset.wrapping_add(page as u64).rotate_left(23),
        );
        for word in chunk.chunks_mut(8).take(2) {
            let value = rng.next_u64().to_le_bytes();
            word.copy_from_slice(&value[..word.len()]);
        }
    }
}

/// Writes `bytes` of distinct high-entropy data, so the file is fully allocated
/// and storage-side compression or deduplication cannot manufacture bandwidth.
///
/// A sparse file would let reads be answered from a hole without the device
/// being touched at all, which would report a storage speed the machine does
/// not have.
fn fill(file: &File, bytes: u64, reporter: &dyn ModuleReporter) -> io::Result<Vec<u8>> {
    let mut rng = SplitMix64::new(CORPUS_SEED ^ 0x5707_4A6E);
    let mut block = vec![0u8; LARGE_BLOCK];
    let mut expected = Vec::with_capacity(2 * SMALL_BLOCK);
    let mut written = 0u64;
    while written < bytes {
        check_cancelled(reporter)?;
        let take = (bytes - written).min(block.len() as u64) as usize;
        fill_random(&mut block[..take], &mut rng);
        file.write_all_at(&block[..take], written)?;
        if written == 0 {
            expected.extend_from_slice(&block[..SMALL_BLOCK]);
        }
        written += take as u64;
        if written == bytes {
            expected.extend_from_slice(&block[take - SMALL_BLOCK..take]);
        }
    }
    check_cancelled(reporter)?;
    file.sync_all()?;
    Ok(expected)
}

// ---------------------------------------------------------------------------
// Sizing
// ---------------------------------------------------------------------------

/// The fixture size decision, recorded so a reader can see what was measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub fixture_bytes: u64,
    /// True when free space, not the preferred size, chose the fixture.
    pub constrained: bool,
}

impl Plan {
    /// Sizes the fixture against the free space actually available.
    ///
    /// Unknown free space yields the minimum, never the preferred size: the
    /// same rule preflight applies when it treats an unknown disk as unsafe.
    pub fn for_free_space(free_bytes: Option<u64>) -> Self {
        let Some(free) = free_bytes.filter(|f| *f > 0) else {
            return Self {
                fixture_bytes: MIN_FIXTURE_BYTES,
                constrained: true,
            };
        };
        let affordable = free / FREE_SPACE_DIVISOR;
        // `MIN_FIXTURE_BYTES <= PREFERRED_FIXTURE_BYTES` is a compile-time
        // invariant, so the clamp cannot invert.
        const _: () = assert!(MIN_FIXTURE_BYTES <= PREFERRED_FIXTURE_BYTES);
        let fixture_bytes = affordable.clamp(MIN_FIXTURE_BYTES, PREFERRED_FIXTURE_BYTES)
            // Whole large blocks, so every offset the workloads compute is
            // aligned and in range.
            & !(LARGE_BLOCK as u64 - 1);
        Self {
            fixture_bytes: fixture_bytes.max(LARGE_BLOCK as u64),
            constrained: affordable < PREFERRED_FIXTURE_BYTES,
        }
    }

    /// The free-space share and the safety margin must both hold.
    pub fn fits_in(self, free_bytes: Option<u64>) -> bool {
        fits_space(self.fixture_bytes, free_bytes)
    }
}

fn fits_space(bytes: u64, free: Option<u64>) -> bool {
    free.is_some_and(|n| bytes <= n / FREE_SPACE_DIVISOR && bytes <= n.saturating_sub(FREE_MARGIN))
}

fn peak_memory_bytes(fixture_bytes: u64, memory_backed: bool) -> u64 {
    // Include aligned I/O, latency observations, workers and results.
    let buffers = 4 << 20;
    if memory_backed {
        fixture_bytes.saturating_add(buffers)
    } else {
        buffers
    }
}

fn require_fixture_memory(bytes: u64, available: u64) -> io::Result<()> {
    let peak = peak_memory_bytes(bytes, true);
    if available == 0 || peak as f64 / available as f64 > crate::MEMORY_BLOCK_SHARE {
        return Err(io::Error::other(format!(
            "memory-backed storage needs {peak} bytes including buffers, above the RAM budget with {available} bytes available"
        )));
    }
    Ok(())
}

fn storage_warning(direct: bool, filesystem: &str) -> Option<Warning> {
    if direct && !matches!(filesystem, "tmpfs" | "ramfs" | "hugetlbfs" | "unknown") {
        return None;
    }
    Some(Warning {
        code: WarningCode::ValidationFailed,
        message: format!(
            "Storage results require review (filesystem {filesystem}, direct I/O probe passed {direct}). Buffered, memory-backed or unidentified storage cannot establish device performance."
        ),
        metric_key: None,
    })
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// Logical payload counts include only completed requests. The operating
/// system and storage stack can turn one request into several physical I/Os.
#[derive(Default, Debug)]
struct Completed {
    ops: u64,
    writes: u64,
    latencies: Vec<f64>,
}

impl Completed {
    fn add(&mut self, part: Self) {
        self.ops += part.ops;
        self.writes += part.writes;
        if !part.latencies.is_empty() {
            self.latencies = part.latencies; // Only one QD1 worker captures latency.
        }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Ramp,
    Probe,
    Repetition,
}

/// An independent, deterministic stream per phase, attempt and synchronous
/// worker. Do not replay a calibration prefix as the first warm-up.
fn stream_seed(index: usize, phase: Phase, attempt: u32, worker: usize) -> u64 {
    let tag =
        ((index as u64) << 56) | ((phase as u64) << 48) | (u64::from(attempt) << 8) | worker as u64;
    SplitMix64::new(CORPUS_SEED ^ tag).next_u64()
}

impl Workload {
    /// One share each for the ramp, all calibration probes combined and
    /// each repetition. Mixed I/O is charged as if every operation writes.
    fn operation_limit(&self, target_ms: u64) -> u64 {
        let quarter_shares = match self.access {
            Access::SequentialRead => return PREFERRED_FIXTURE_BYTES / LARGE_BLOCK as u64,
            Access::RandomRead => return 1 << 17,
            Access::SequentialWrite => 8,
            Access::RandomWrite if self.queue_depth == DEEP_QUEUE => 6,
            Access::RandomMixed => 4,
            Access::RandomWrite | Access::Fsync => 1,
        };
        let bytes = write_share(target_ms).saturating_mul(quarter_shares) / 4;
        let depth = self.queue_depth as u64;
        let max_ops = if self.access == Access::SequentialWrite {
            PREFERRED_FIXTURE_BYTES / LARGE_BLOCK as u64
        } else {
            1 << 17
        };
        let ops = (bytes / self.access.block_bytes() as u64).min(max_ops);
        ops / depth * depth
    }
}

fn write_share(target_ms: u64) -> u64 {
    (ASSUMED_WRITE_MIB_S << 20).saturating_mul(target_ms) / 1000
}

struct Calibration {
    operations: u64,
    probe_ops: u64,
    probes: u32,
    limited: bool,
}

fn calibrate_batches(
    workload: &Workload,
    target_ms: u64,
    reporter: &dyn ModuleReporter,
    mut probe: impl FnMut(u32, u64) -> io::Result<f64>,
) -> Result<Calibration, ModuleError> {
    let depth = workload.queue_depth as u64;
    let limit = workload.operation_limit(target_ms);
    if limit < depth {
        return Err(ModuleError::Precondition(
            "storage operation budget is empty".into(),
        ));
    }
    let mut probes = 0;
    let mut remaining = limit;
    let mut error = None;
    let batches = calibrate_with(target_ms, reporter, |batches| {
        let requested = batches * depth;
        let actual = requested.min(remaining);
        let elapsed = probe(probes, actual);
        remaining -= actual;
        probes += 1;
        match elapsed {
            Ok(ms) if remaining == 0 => {
                // Stop the search. Extrapolate from the actual number of
                // batches even if only a partial probe budget remained.
                (ms * requested as f64 / actual as f64).max(target_ms as f64 / 4.0)
            }
            Ok(ms) => ms,
            Err(problem) => {
                error = Some(problem);
                f64::MAX
            }
        }
    })?;
    if reporter.is_cancelled() {
        return Err(ModuleError::Cancelled);
    }
    if let Some(error) = error {
        return Err(ModuleError::Workload(format!(
            "{} calibration: {error}",
            workload.key
        )));
    }
    Ok(Calibration {
        operations: (batches * depth).min(limit),
        probe_ops: limit - remaining,
        probes,
        limited: batches * depth >= limit || remaining == 0,
    })
}

/// QD16 is a target of sixteen synchronous jobs, at most one outstanding
/// request per job. Start together, and stripe block ownership across workers
/// so two writes to a block can never race. No device depth is inferred.
struct Batch<'a> {
    fixture: &'a Fixture,
    workload: &'a Workload,
    reporter: &'a dyn ModuleReporter,
    index: usize,
    phase: Phase,
    attempt: u32,
}

impl Batch<'_> {
    fn run(&self, ops: u64) -> io::Result<Completed> {
        use std::sync::{Barrier, RwLock};
        let threads = self.workload.queue_depth;
        let depth = threads as u64;
        let blocks = self.fixture.bytes / self.workload.access.block_bytes() as u64;
        if ops == 0 || !ops.is_multiple_of(depth) || blocks < depth || !blocks.is_multiple_of(depth)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "incomplete storage batch or stripe",
            ));
        }
        check_cancelled(self.reporter)?;
        let failed = AtomicBool::new(false);
        let start = Barrier::new(threads);
        let launched = RwLock::new(false);
        std::thread::scope(|scope| {
            // Do not let any worker enter the barrier until every spawn
            // succeeded. On a spawn error the guard drops with false.
            let mut ready = launched
                .write()
                .map_err(|_| io::Error::other("storage launch failed"))?;
            let mut handles = Vec::with_capacity(threads);
            for worker in 0..threads {
                let (launched, start, failed) = (&launched, &start, &failed);
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    if !*launched
                        .read()
                        .map_err(|_| io::Error::other("storage launch failed"))?
                    {
                        return Ok(Completed::default());
                    }
                    start.wait();
                    let result = self.worker(worker, ops / depth, blocks / depth, failed);
                    if result.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    result
                })?);
            }
            *ready = true;
            drop(ready);
            let mut total = Completed::default();
            for handle in handles {
                total.add(
                    handle
                        .join()
                        .map_err(|_| io::Error::other("storage worker panicked"))??,
                );
            }
            if total.ops != ops {
                return Err(io::Error::other("incomplete storage operation count"));
            }
            Ok(total)
        })
    }

    fn worker(
        &self,
        worker: usize,
        ops: u64,
        blocks: u64,
        failed: &AtomicBool,
    ) -> io::Result<Completed> {
        let seed = stream_seed(self.index, self.phase, self.attempt, worker);
        let workload = self.workload;
        let block = workload.access.block_bytes();
        let mut buffer = AlignedBuffer::new(block, 0);
        if !buffer.is_aligned() {
            return Err(io::Error::other(
                "could not obtain an aligned buffer for direct I/O",
            ));
        }
        let mut rng = SplitMix64::new(seed);
        fill_random(buffer.as_mut_slice(), &mut rng);
        let capture = workload.latency_key.is_some() && matches!(self.phase, Phase::Repetition);
        let mut result = Completed::default();
        if capture {
            result.latencies.reserve_exact(ops as usize);
        }
        let mut cursor = seed % blocks;
        for generation in 0..ops {
            check_cancelled(self.reporter)?;
            if failed.load(Ordering::Relaxed) {
                break;
            }
            let local = match workload.access {
                Access::SequentialRead | Access::SequentialWrite => {
                    let at = cursor;
                    cursor = (cursor + 1) % blocks;
                    at
                }
                _ => rng.next_u64() % blocks,
            };
            let offset = (local * workload.queue_depth as u64 + worker as u64) * block as u64;
            let write = match workload.access {
                Access::RandomMixed => rng.next_u64() % 100 >= MIXED_READ_SHARE,
                access => access.writes(),
            };
            if write {
                stamp_write(buffer.as_mut_slice(), seed, generation, offset);
            }
            let started = capture.then(Instant::now);
            if write {
                self.fixture.file.write_all_at(buffer.as_slice(), offset)?;
                if workload.access == Access::Fsync {
                    self.fixture.file.sync_data()?;
                }
            } else {
                self.fixture
                    .file
                    .read_exact_at(buffer.as_mut_slice(), offset)?;
            }
            if let Some(started) = started {
                result
                    .latencies
                    .push(started.elapsed().as_secs_f64() * 1000.0);
            }
            result.ops += 1;
            result.writes += u64::from(write);
        }
        Ok(result)
    }
}

/// The `p`-th percentile of `values`, by nearest rank.
///
/// Nearest-rank rather than an interpolating definition: a latency percentile
/// should be a latency that actually occurred, not an average of two that
/// straddle it.
fn percentile(values: &mut [f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let rank = if p == TAIL_PERCENTILE {
        (99 * values.len()).div_ceil(100)
    } else {
        ((p / 100.0) * values.len() as f64).ceil() as usize
    };
    values
        .get(rank.saturating_sub(1).min(values.len() - 1))
        .copied()
}

/// Additional order statistics on the same sorted operation times. The
/// primary p99 keeps its original representation. These observations never
/// enter the metric basket or the timed I/O loop. Require at least one
/// position above each requested rank, irrespective of ties.
fn diagnostic_quantiles(sorted: &[f64]) -> Vec<serde_json::Value> {
    let n = sorted.len();
    [(500, 2), (950, 20), (999, 1000)]
        .into_iter()
        .filter(|&(_, denominator)| n >= denominator)
        .map(|(permille, denominator)| {
            let rank = n - n / denominator;
            let value = sorted[rank - 1];
            let less = sorted.partition_point(|&x| x < value);
            let upper = sorted.partition_point(|&x| x <= value);
            serde_json::json!({
                "permille": permille, "rank":rank, "value_ms":value,
                "less":less, "equal":upper-less,
            })
        })
        .collect()
}

/// Never drop just the unresolved repetitions. The entire rank trace stays
/// in io_counts even if it cannot supply a latency ratio.
fn tail_summary(
    operations: u64,
    expected: usize,
    tails: &[f64],
) -> Result<darcbench_protocol::stats::Summary, &'static str> {
    if operations < MIN_LATENCY_SAMPLES as u64 {
        return Err("a repetition had fewer than 100 operations");
    }
    if tails.len() != expected {
        return Err("the measured rank series was incomplete");
    }
    if tails.iter().any(|t| !t.is_finite() || *t <= 0.0) {
        return Err("at least one p99 was below timer resolution");
    }
    summarize(tails).ok_or("no measured ranks were usable")
}

/// Retains one derived tail observation for every measured repetition.
fn tail_samples(sources: &[MetricSample], tails: &[f64]) -> Vec<MetricSample> {
    sources
        .iter()
        .filter(|sample| !sample.warmup)
        .zip(tails.iter().copied())
        .enumerate()
        .map(|(rep, (source, value))| MetricSample {
            rep: rep as u32,
            value,
            duration_ms: source.duration_ms,
            warmup: false,
        })
        .collect()
}

/// How much the last third of the measured repetitions gave up against the
/// first third.
///
/// A short run can observe drift but cannot establish steady state or
/// distinguish cache exhaustion from thermal limits or competing workloads.
/// The ratio is **direction-adjusted**, so it always means "fraction of the
/// opening performance still there at the end", whatever the metric counts. A
/// bare `last / first` only means that for a throughput metric; on
/// `latency_fsync.mean`, where the numbers grow as the device gets worse, it
/// inverts. A write and sync pair that degraded from 0.4 ms to 1.6 ms
/// would score 4.0 and pass
/// silently, while a device that *warmed up* would score 0.25 and be degraded
/// for improving. `darcbench-scoring::sustained` makes the same adjustment for
/// the same reason.
fn short_run_retention_ratio(measured: &[f64], direction: Direction) -> Option<f64> {
    // Four is the floor at which "first part versus last part" means anything.
    // It used to be six, which quietly disabled the whole signal on the `quick`
    // profile - the one most people run - because that profile measures five
    // repetitions. A methodology requirement that silently does not apply to
    // the default profile is not a requirement.
    if measured.len() < 4 {
        return None;
    }
    let third = (measured.len() / 3).max(1);
    let median = |slice: &[f64]| summarize(slice).map(|summary| summary.median);
    let first = median(&measured[..third])?;
    let last = median(&measured[measured.len() - third..])?;
    // Both ends must be positive: the inverted direction divides by `last`, and
    // a zero or a NaN on either side makes the ratio meaningless rather than
    // merely extreme.
    if first <= 0.0 || last <= 0.0 || !first.is_finite() || !last.is_finite() {
        return None;
    }
    let retained = match direction {
        Direction::HigherIsBetter => last / first,
        Direction::LowerIsBetter => first / last,
    };
    retained.is_finite().then_some(retained)
}

/// Flag a large difference between the opening and closing windows. Quick
/// has just one observation per window and cannot establish a trend.
const STEADY_STATE_FLOOR: f64 = 0.70;

/// Operations run and discarded before calibrating each workload.
///
/// The ramp is charged to the write quota. Its brevity cannot establish
/// steady state or guarantee that all controller caches are cold.
const RAMP_OPS: u64 = 64;

// ---------------------------------------------------------------------------
// The module
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct StorageMixed {
    manifest: ModuleManifest,
}

impl Default for StorageMixed {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageMixed {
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
                title: "Mixed storage workloads".to_string(),
                purpose: "Measure sequential and random 4 KiB I/O on a private regular file, \
                          including single-worker p99 latency and the mean time per 4 KiB write \
                          plus data sync. Report logical throughput for one or sixteen synchronous \
                          workers.".into(),
                repetition_policy: RepetitionPolicy::Profiled,
                safety_class: SafetyClass::WritesTemporaryFiles,
                dependencies: vec![],
                max_bytes_written: PREFERRED_FIXTURE_BYTES,
                max_network_bytes: 0,
                cleanup: "The agent exclusively creates one empty file, unlinks it before filling, \
                          and uses the same descriptor throughout. Closing the last descriptor \
                          releases the file after success, failure, cancellation or process exit. \
                          Existing paths are refused and left intact.".into(),
                validation: vec![
                    "Every workload requires at least five measured repetitions. Repetitions \
                     shorter than 20 ms are retained with a validation warning.".into(),
                    "Refusing direct I/O, reporting an unknown filesystem or using memory-backed \
                     storage downgrades the result.".into(),
                    "The fixture must be an unlinked regular file of the expected length. Its first \
                     and last 4 KiB blocks must match the generated data before measurement.".into(),
                    "Write limits cover preparation, all probes, warm-ups and measurements. The \
                     first I/O error aborts the module.".into(),
                    "The direct I/O probe requires one full 4 KiB read. A short read aborts the module.".into(),
                    "Each QD1 p99 requires at least 100 operations and a positive nearest rank latency \
                     in every measured repetition. Retain unresolved ranks in the observation trace.".into(),
                    "For QD1 random reads and writes, record diagnostic p50, p95 and p99.9 at \
                     nearest rank from at least 2, 20 and 1000 operations per repetition, \
                     respectively. Include ties and exclude warm-ups.".into(),
                    "Write workloads report direction-adjusted short-run retention. A ratio below \
                     0.70 raises a validation warning.".into(),
                    "Primary metrics trigger a high-variance warning when both CV and scaled \
                     relative MAD exceed 0.20. A p99 CV above 0.60 is informational.".into(),
                ],
                limitations: vec![
                    "Results include the configured filesystem and storage stack. A successful \
                     direct I/O probe cannot prove that all caches were bypassed.".into(),
                    "Device evidence describes visible slots and supported two-member Linux RAID1 \
                     mirrors at observation time. Physical independence and data equality are unproven.".to_string(),
                    "QD16 describes sixteen synchronous workers with disjoint block stripes. Actual \
                     device queue depth is unobserved. Throughput includes thread creation, \
                     scheduling and buffer preparation.".into(),
                    "The short-run retention ratio measures drift during this test. There is no SSD \
                     preconditioning or steady-state claim.".into(),
                    "Free space determines the offset range. A workload can hit its operation limit \
                     before the target duration on fast storage.".into(),
                    "The historical latency_fsync.mean key includes one random write and one \
                     data-only sync per operation, plus repetition overhead. This cannot \
                     demonstrate survival of power loss.".into(),
                ],
                comparability: vec![
                    "module.version".to_string(),
                    "agent.build_target".to_string(),
                    // Bind the file actually used, even on a non-root mount.
                    "filesystem".to_string(),
                    "plan.fixture_bytes".to_string(),
                    "plan.direct_io".to_string(),
                    "scratch_mount".to_string(),
                ],
                // Storage is physically noisier than CPU or memory: background
                // writeback, garbage collection and neighbouring tenants all
                // land here. `docs/BENCHMARK-METHODOLOGY.md` targets < 0.10 for
                // a good run and 0.20 as the acceptable ceiling.
                stability_cv_bound: 0.20,
            },
        }
    }
}

impl BenchmarkModule for StorageMixed {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    fn estimated_duration_s(&self, params: &ModuleParams) -> u64 {
        let shapes = WORKLOADS.len() as u64;
        let reps = u64::from(params.warmup_reps) + u64::from(params.measured_reps);
        let measuring = (shapes * (reps + 2))
            .saturating_mul(params.target_rep_ms)
            .div_ceil(1000);
        // Plus creating and flushing the fixture before anything is measured.
        let plan = Plan::for_free_space(params.facts.free_scratch_bytes);
        let fill_s = (plan.fixture_bytes / (1 << 20)).div_ceil(ASSUMED_WRITE_MIB_S);
        measuring + fill_s
    }

    fn estimated_peak_memory_bytes(&self, params: &ModuleParams) -> u64 {
        let bytes = Plan::for_free_space(params.facts.free_scratch_bytes).fixture_bytes;
        // Unknown backing is budgeted conservatively. The descriptor check
        // sees the actual mount even if the directory changes after preview.
        let memory_backed = params
            .scratch_dir
            .as_deref()
            .and_then(StorageInfo::memory_backed_for_or_ancestor)
            .unwrap_or(true);
        peak_memory_bytes(bytes, memory_backed)
    }

    fn estimated_write_volume_bytes(&self, params: &ModuleParams) -> u64 {
        let plan = Plan::for_free_space(params.facts.free_scratch_bytes);
        let phases = u64::from(params.warmup_reps) + u64::from(params.measured_reps) + 2;
        plan.fixture_bytes.saturating_add(
            write_share(params.target_rep_ms)
                .saturating_mul(5)
                .saturating_mul(phases),
        )
    }

    fn run(
        &self,
        params: &ModuleParams,
        reporter: &dyn ModuleReporter,
    ) -> Result<ModuleOutput, ModuleError> {
        let Some(scratch) = params.scratch_dir.as_deref() else {
            return Err(ModuleError::Precondition(
                "no scratch directory was provided, and this module will not choose one".into(),
            ));
        };

        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let plan = Plan::for_free_space(params.facts.free_scratch_bytes);
        if !plan.fits_in(params.facts.free_scratch_bytes) {
            return Err(ModuleError::Precondition(format!(
                "insufficient scratch space for the {} MiB fixture and safety margin",
                plan.fixture_bytes >> 20,
            )));
        }
        if params.measured_reps < 5
            || WORKLOADS
                .iter()
                .any(|w| w.operation_limit(params.target_rep_ms) == 0)
        {
            return Err(ModuleError::Precondition(
                "storage needs five repetitions and a positive operation budget".into(),
            ));
        }
        let fixture = Fixture::create(scratch, plan.fixture_bytes, reporter).map_err(|e| {
            if reporter.is_cancelled() {
                ModuleError::Cancelled
            } else {
                ModuleError::Precondition(format!("could not create the fixture: {e}"))
            }
        })?;
        let mut writes = plan.fixture_bytes;
        let mut counts = serde_json::Map::new();

        let mut metrics = Vec::new();
        let mut warnings = Vec::new();
        let mut calibration = serde_json::Map::new();
        let mut short_run_retention = serde_json::Map::new();

        let total_units = WORKLOADS.len() as f64;
        let mut completed_units = 0.0f64;

        for (index, workload) in WORKLOADS.iter().enumerate() {
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            let batch = |phase, attempt| Batch {
                fixture: &fixture,
                workload,
                reporter,
                index,
                phase,
                attempt,
            };
            let block = workload.access.block_bytes() as u64;
            let limit = workload.operation_limit(params.target_rep_ms);
            let ramp_ops = RAMP_OPS.min(limit);
            fixture.file.sync_all().map_err(|error| {
                ModuleError::Workload(format!(
                    "{}: could not quiesce before calibrating: {error}",
                    workload.key
                ))
            })?;
            let mut totals = batch(Phase::Ramp, 0).run(ramp_ops).map_err(|error| {
                if reporter.is_cancelled() {
                    ModuleError::Cancelled
                } else {
                    ModuleError::Workload(format!("{} ramp: {error}", workload.key))
                }
            })?;
            let mut probe_batches = Vec::new();
            let calibration_plan =
                calibrate_batches(workload, params.target_rep_ms, reporter, |probe, ops| {
                    let started = Instant::now();
                    let done = batch(Phase::Probe, probe).run(ops)?;
                    let ms = started.elapsed().as_secs_f64() * 1000.0;
                    probe_batches.push(done.ops);
                    totals.add(done);
                    Ok(ms)
                })?;
            let ops = calibration_plan.operations;
            calibration.insert(format!("{}.operations", workload.key), ops.into());

            let mut tail_per_rep = Vec::new();
            let mut measured_writes = Vec::new();
            let mut tail_observations = Vec::new();
            let outcome = try_time_reps(
                params,
                reporter,
                workload.key,
                workload.unit,
                completed_units,
                total_units,
                |rep| {
                    let started = Instant::now();
                    let mut done = batch(Phase::Repetition, rep).run(ops).map_err(|error| {
                        if reporter.is_cancelled() {
                            ModuleError::Cancelled
                        } else {
                            ModuleError::Workload(format!("{}: {error}", workload.key))
                        }
                    })?;
                    let seconds = started.elapsed().as_secs_f64();
                    if seconds == 0.0 {
                        return Err(ModuleError::Workload(
                            "storage batch clock did not advance".into(),
                        ));
                    }
                    if rep >= params.warmup_reps {
                        measured_writes.push(done.writes);
                        if let Some(tail) = percentile(&mut done.latencies, TAIL_PERCENTILE) {
                            tail_per_rep.push(tail);
                            // Outside the batch clock. The strict lower and
                            // inclusive upper ranks bracket ties at p99.
                            let less = done.latencies.partition_point(|&value| value < tail);
                            let upper = done.latencies.partition_point(|&value| value <= tail);
                            tail_observations.push(serde_json::json!({
                                "p99_ms": tail,
                                "less": less,
                                "equal": upper - less,
                                "sum_ms": done.latencies.iter().sum::<f64>(),
                                "quantiles": diagnostic_quantiles(&done.latencies),
                            }));
                        }
                    }
                    totals.ops += done.ops;
                    totals.writes += done.writes;
                    let value = match workload.access {
                        Access::SequentialRead | Access::SequentialWrite => {
                            (done.ops * block) as f64 / (1024.0 * 1024.0) / seconds
                        }
                        Access::Fsync => seconds * 1000.0 / done.ops as f64,
                        _ => done.ops as f64 / seconds,
                    };
                    Ok((value, seconds * 1000.0))
                },
            )?;
            if reporter.is_cancelled() {
                return Err(ModuleError::Cancelled);
            }
            warnings.extend(outcome.warnings);
            let summary = summarize(&outcome.measured)
                .ok_or_else(|| ModuleError::NoSamples(workload.key.to_string()))?;
            writes += totals.writes * block;
            counts.insert(
                workload.key.into(),
                serde_json::json!({
                    "synchronous_jobs": workload.queue_depth,
                    "ramp_operations": ramp_ops,
                    "probe_count": calibration_plan.probes,
                    "probe_operations": calibration_plan.probe_ops,
                    "probe_batches": probe_batches,
                    "tail_observations": tail_observations,
                    "operations_per_repetition": ops,
                    "phase_operation_limit": limit,
                    "budget_limited": calibration_plan.limited,
                    "operations_all_phases": totals.ops,
                    "writes_all_phases": totals.writes,
                    "measured_write_counts": measured_writes,
                    "logical_write_bytes": totals.writes * block,
                    "p99_rank": workload.latency_key.map(|_| (99 * ops).div_ceil(100)),
                }),
            );

            if let Some(cv) = summary.cv {
                if summary.is_unstable(self.manifest.stability_cv_bound) {
                    let warning = Warning {
                        code: WarningCode::HighVariance,
                        message: format!(
                            "`{}` varied by {:.1}% between repetitions (bound {:.0}%). On shared \
                             storage this usually means a neighbouring tenant or background \
                             garbage collection rather than a measurement fault.",
                            workload.key,
                            cv * 100.0,
                            self.manifest.stability_cv_bound * 100.0
                        ),
                        metric_key: Some(workload.key.to_string()),
                    };
                    reporter.warn(warning.clone());
                    warnings.push(warning);
                }
            }

            // Short-run retention, for the shapes that write.
            if workload.access.writes() {
                if let Some(ratio) =
                    short_run_retention_ratio(&outcome.measured, workload.direction)
                {
                    short_run_retention.insert(workload.key.to_string(), serde_json::json!(ratio));
                    if ratio < STEADY_STATE_FLOOR {
                        let warning = Warning {
                            code: WarningCode::ValidationFailed,
                            message: format!(
                                "`{}` retained {:.0}% of its opening performance within this \
                                 short run. The samples alone cannot identify the cause. Check \
                                 contention, storage limits and temperatures over a longer run.",
                                workload.key,
                                ratio * 100.0
                            ),
                            metric_key: Some(workload.key.to_string()),
                        };
                        reporter.warn(warning.clone());
                        warnings.push(warning);
                    }
                }
            }

            let retained_tail_samples = workload
                .latency_key
                .map(|_| tail_samples(&outcome.samples, &tail_per_rep));

            metrics.push(Metric {
                key: workload.key.to_string(),
                label: workload.label.to_string(),
                unit: workload.unit.to_string(),
                direction: workload.direction,
                value: summary.median,
                outliers: metric_outlier_indices(&outcome.samples, 3.5),
                summary,
                samples: outcome.samples,
                measures_dispersion: false,
                tail_quantile: false,
            });

            if let Some(latency_key) = workload.latency_key {
                let tails = tail_per_rep;
                match tail_summary(ops, outcome.measured.len(), &tails) {
                    Ok(tail_summary) => {
                        let samples = retained_tail_samples.unwrap_or_default();
                        // An erratic tail is a fact about the device, and this
                        // is the only place that knows enough to say so: the
                        // percentile, how many operations fed it, and that it
                        // is an order statistic rather than a mean.
                        //
                        // It is reported and not enforced. A tail quantile
                        // drifts between repetitions on a machine behaving
                        // perfectly, because a handful of slow operations
                        // decide it - so a bound on its variation would
                        // disqualify hardware rather than describe it. The
                        // widest bound in the suite, at three times the
                        // throughput bound, because even that is generous.
                        if let Some(cv) = tail_summary.cv {
                            if cv > self.manifest.stability_cv_bound * 3.0 {
                                warnings.push(Warning {
                                    // Informational, not `HighVariance`.
                                    // `WarningCode::degrades_result` is true for high
                                    // variance, so raising that code here would degrade
                                    // the module and land the run back in `Partial` by a
                                    // second route - undoing the exemption two fields up.
                                    code: WarningCode::Informational,
                                    message: format!(
                                        "`{latency_key}` varied by {:.0}% between repetitions. \
                                         Tail percentiles are sensitive to rare events. Review \
                                         each observation before comparing these results.",
                                        cv * 100.0
                                    ),
                                    metric_key: Some(latency_key.to_string()),
                                });
                            }
                        }
                        metrics.push(Metric {
                            key: latency_key.to_string(),
                            label: format!("{} p{TAIL_PERCENTILE:.0} latency", workload.label),
                            unit: TAIL_UNIT.to_string(),
                            direction: TAIL_DIRECTION,
                            value: tail_summary.median,
                            outliers: outlier_indices(&tails, 3.5),
                            summary: tail_summary,
                            samples,
                            measures_dispersion: false,
                            tail_quantile: true,
                        });
                    }
                    Err(reason) => {
                        let warning = Warning {
                            code: WarningCode::ValidationFailed,
                            message: format!("`{latency_key}` withheld because {reason}. Raw observations remain in io_counts."),
                            metric_key: Some(latency_key.to_string()),
                        };
                        reporter.warn(warning.clone());
                        warnings.push(warning);
                    }
                }
            }

            completed_units += 1.0;
        }

        if reporter.is_cancelled() {
            return Err(ModuleError::Cancelled);
        }
        let mut context = serde_json::Map::new();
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
                "fixture_bytes": plan.fixture_bytes,
                "constrained_by_free_space": plan.constrained,
                "direct_io": fixture.direct,
                "small_block_bytes": SMALL_BLOCK,
                "large_block_bytes": LARGE_BLOCK,
                "deep_queue_depth": DEEP_QUEUE,
                "mixed_read_share_pct": MIXED_READ_SHARE,
                "queue_model": "synchronous_workers",
                "offset_policy": "interleaved_stripes_with_replacement",
                "durability_operation": "random_write_4k_then_fdatasync",
                "tail_statistic": "median_of_repetition_nearest_rank_p99",
                "minimum_tail_operations": MIN_LATENCY_SAMPLES,
                "target_rep_ms": params.target_rep_ms,
                "warmup_reps": params.warmup_reps,
                "measured_reps": params.measured_reps,
            }),
        );
        let mount = fixture.stable_mount().map(|m| bind_to_inventory(m, params));
        // Always trust fstatfs for the memory guard, including when procfs is
        // unavailable. Withhold a device claim after an observed mount change.
        let filesystem = fixture
            .memory_filesystem
            .or_else(|| mount.as_ref().map(|m| m.filesystem.as_str()))
            .unwrap_or("unknown");
        if let Some(warning) = storage_warning(fixture.direct, filesystem) {
            reporter.warn(warning.clone());
            warnings.push(warning);
        }
        context.insert("filesystem".into(), filesystem.into());
        context.insert(
            "scratch_mount".into(),
            serde_json::to_value(mount)
                .map_err(|_| ModuleError::Workload("could not encode the scratch mount".into()))?,
        );
        context.insert("io_counts".into(), serde_json::Value::Object(counts));
        context.insert("logical_write_bytes".into(), writes.into());
        context.insert(
            "logical_write_limit_bytes".into(),
            self.estimated_write_volume_bytes(params).into(),
        );
        context.insert("calibration".into(), serde_json::Value::Object(calibration));
        context.insert(
            "short_run_retention_ratio".into(),
            serde_json::Value::Object(short_run_retention),
        );

        Ok(ModuleOutput {
            metrics,
            warnings,
            context,
        })
    }
}

#[cfg(test)]
// In tests, `unwrap`/`expect` panicking *is* the failure signal.
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::module::{MachineFacts, NullReporter};
    use darcbench_protocol::Profile;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let nonce = darcbench_protocol::RunId::try_new().unwrap();
            let dir = std::env::temp_dir().join(format!("darcbench-storage-{name}-{nonce}"));
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Small, fast parameters that still exercise the whole path.
    fn fast_params(scratch: &Scratch) -> ModuleParams {
        ModuleParams {
            warmup_reps: 1,
            measured_reps: 5,
            adaptive_cpu_memory: false,
            target_rep_ms: 25,
            threads: 2,
            facts: MachineFacts {
                free_scratch_bytes: Some(3 << 30),
                ..Default::default()
            },
            scratch_dir: Some(scratch.0.clone()),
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
    fn manifest_is_well_formed() {
        let module = StorageMixed::new();
        let m = module.manifest();
        let published: serde_json::Value = serde_json::from_str(include_str!(
            "../../../benchmarks/storage/storage.mixed.json"
        ))
        .unwrap();
        let compiled = serde_json::to_value(m).unwrap();
        for (key, value) in compiled.as_object().unwrap() {
            let expected = if key == "repetition_policy" {
                &published["repetitions"]["kind"]
            } else {
                &published[key]
            };
            assert_eq!(expected, value, "manifest mismatch in {key}");
        }
        assert_eq!(m.id.as_str(), MODULE_ID);
        assert_eq!(m.version, VERSION);
        assert_eq!(
            m.safety_class,
            SafetyClass::WritesTemporaryFiles,
            "a module that writes must declare that it writes"
        );
        assert!(
            m.max_bytes_written > 0,
            "the disk guard needs a real upper bound"
        );
        assert_eq!(
            m.max_network_bytes, 0,
            "storage.mixed must not use the network"
        );
        assert!(
            m.dependencies.is_empty(),
            "the module must be self-contained"
        );
        assert!(!m.validation.is_empty());
        assert!(!m.limitations.is_empty());
        assert!(m.stability_cv_bound > 0.0);
    }

    #[test]
    fn metric_keys_are_unique_and_in_the_reference_alphabet() {
        let keys: Vec<_> = metric_specs().iter().map(|spec| spec.key).collect();
        let unique: std::collections::BTreeSet<&&str> = keys.iter().collect();
        assert_eq!(keys.len(), unique.len(), "duplicate metric key");
        for key in keys {
            for segment in key.split('.') {
                let mut chars = segment.chars();
                assert!(
                    chars.next().is_some_and(|c| c.is_ascii_lowercase()),
                    "`{key}`: segment `{segment}` must start with a lowercase letter"
                );
                assert!(
                    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                    "`{key}`: segment `{segment}` must match [a-z][a-z0-9_]*"
                );
            }
        }
    }

    // --- safety ------------------------------------------------------------

    #[test]
    fn fixture_is_private_unlinked_and_independent_of_later_path_changes() {
        let scratch = Scratch::new("unlink");
        let path = scratch.0.join(FIXTURE_NAME);
        let fixture =
            Fixture::create(&scratch.0, SMALL_BLOCK as u64, &NullReporter::default()).unwrap();
        let metadata = fixture.file.metadata().unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.nlink(), 0);
        assert_eq!(metadata.mode() & 0o077, 0);
        assert_eq!(metadata.len(), SMALL_BLOCK as u64);
        assert!(!path.exists());
        std::fs::write(&path, b"replacement").unwrap();
        let block = AlignedBuffer::new(SMALL_BLOCK, 1);
        fixture.file.write_all_at(block.as_slice(), 0).unwrap();
        drop(fixture);
        assert_eq!(std::fs::read(path).unwrap(), b"replacement");
    }

    #[test]
    fn fixture_refuses_foreign_data_links_and_nonprivate_roots() {
        let scratch = Scratch::new("ownership");
        let path = scratch.0.join(FIXTURE_NAME);
        let decoy = scratch.0.join("other");
        let reporter = NullReporter::default();
        let create = || Fixture::create(&scratch.0, SMALL_BLOCK as u64, &reporter);
        std::fs::write(&decoy, b"preserve").unwrap();
        std::fs::hard_link(&decoy, &path).unwrap();
        assert!(create().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"preserve");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&decoy, &path).unwrap();
        assert!(create().is_err());
        assert!(path.is_symlink());
        assert_eq!(std::fs::read(decoy).unwrap(), b"preserve");
        std::fs::remove_file(path).unwrap();
        let alias = scratch.0.join("alias");
        std::os::unix::fs::symlink(&scratch.0, &alias).unwrap();
        assert!(Fixture::create(&alias, SMALL_BLOCK as u64, &reporter).is_err());
        std::fs::set_permissions(
            &scratch.0,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        assert!(create().is_err());
    }

    #[test]
    fn truncated_and_corrupt_fixtures_fail_closed() {
        let scratch = Scratch::new("integrity");
        let fixture = Fixture::create(
            &scratch.0,
            (2 * SMALL_BLOCK) as u64,
            &NullReporter::default(),
        )
        .unwrap();
        let bad = vec![0; 2 * SMALL_BLOCK];
        assert_eq!(
            verify_edges(&fixture.file, fixture.bytes, &bad)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        fixture.file.set_len(0).unwrap();
        assert_eq!(
            verify_edges(&fixture.file, fixture.bytes, &bad)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn a_module_with_no_scratch_directory_refuses_rather_than_choosing_one() {
        let module = StorageMixed::new();
        let params = ModuleParams::for_profile(Profile::Quick);
        assert!(params.scratch_dir.is_none());
        assert!(matches!(
            module.run(&params, &NullReporter::default()),
            Err(ModuleError::Precondition(_))
        ));
    }

    // --- sizing ------------------------------------------------------------

    #[test]
    fn unknown_free_space_is_treated_as_constrained_not_unlimited() {
        let unknown = Plan::for_free_space(None);
        assert_eq!(unknown.fixture_bytes, MIN_FIXTURE_BYTES);
        assert!(unknown.constrained);
        assert!(
            !unknown.fits_in(None),
            "a disk whose free space is unknown must never be written to"
        );
    }

    #[test]
    fn the_fixture_is_a_fraction_of_free_space_and_never_more_than_preferred() {
        let roomy = Plan::for_free_space(Some(1 << 40));
        assert_eq!(roomy.fixture_bytes, PREFERRED_FIXTURE_BYTES);
        assert!(!roomy.constrained);

        let tight = Plan::for_free_space(Some(4 << 30));
        assert!(
            tight.fixture_bytes <= (4u64 << 30) / FREE_SPACE_DIVISOR,
            "the fixture must stay inside its share of free space"
        );
        assert!(tight.constrained);

        // Every plan is a whole number of large blocks, so no offset the
        // workloads compute can run past the end of the file.
        for free in [None, Some(100 << 20), Some(4 << 30), Some(1u64 << 40)] {
            let plan = Plan::for_free_space(free);
            assert_eq!(plan.fixture_bytes % LARGE_BLOCK as u64, 0);
            assert!(plan.fixture_bytes >= LARGE_BLOCK as u64);
        }
    }

    #[test]
    fn buffered_and_volatile_storage_always_degrade_the_result() {
        for (direct, filesystem) in [
            (false, "ext4"),
            (true, "unknown"),
            (true, "tmpfs"),
            (true, "ramfs"),
            (true, "hugetlbfs"),
        ] {
            let warning = storage_warning(direct, filesystem).unwrap();
            assert_eq!(warning.code, WarningCode::ValidationFailed);
            assert!(warning.metric_key.is_none());
            assert!(warning.code.degrades_result());
        }
        assert!(storage_warning(true, "ext4").is_none());
    }

    #[test]
    fn memory_backed_fixtures_need_host_and_cgroup_headroom_before_fill() {
        let bytes = Plan::for_free_space(Some(16 << 30)).fixture_bytes;
        assert_eq!(bytes, 2 << 30);
        assert_eq!(memory_filesystem(0xef53), None);
        assert_eq!(peak_memory_bytes(bytes, false), 4 << 20);
        for magic in [0x0102_1994, 0x8584_58f6, 0x9584_58f6] {
            assert!(memory_filesystem(magic).is_some());
        }
        assert_eq!(peak_memory_bytes(bytes, true), bytes + (4 << 20));
        assert!(require_fixture_memory(bytes, 0).is_err());
        assert!(require_fixture_memory(bytes, 256 << 20).is_err());
        assert!(require_fixture_memory(bytes, 4 << 30).is_ok());
        assert!(require_fixture_memory(596 << 20, 1000 << 20).is_ok());
        assert!(require_fixture_memory(597 << 20, 1000 << 20).is_err());
    }

    #[test]
    fn preflight_estimates_cover_both_space_and_wear() {
        let module = StorageMixed::new();
        let scratch = Scratch::new("estimates");
        let params = fast_params(&scratch);
        assert!(module.estimated_duration_s(&params) > 0);
        // Wear must exceed the space bound: the fixture is written once to
        // create it and then rewritten by every write workload.
        assert!(
            module.estimated_write_volume_bytes(&params)
                > Plan::for_free_space(params.facts.free_scratch_bytes).fixture_bytes,
            "the wear estimate must account for more than just creating the fixture"
        );
    }

    #[test]
    fn quick_qd1_keeps_the_calibrated_count_on_both_sides_of_the_p99_floor() {
        let target = ModuleParams::for_profile(Profile::Quick).target_rep_ms;
        let shapes: Vec<_> = WORKLOADS
            .iter()
            .filter(|w| w.latency_key.is_some())
            .collect();
        assert_eq!(shapes.len(), 2);
        for shape in shapes {
            for (last_ms, expected) in [(67.5, 95), (64.65, 99), (64.0, 100)] {
                // Synthetic probe times. Do not pad a short series to
                // satisfy the release coverage check.
                let mut probes = Vec::new();
                let plan =
                    calibrate_batches(shape, target, &NullReporter::default(), |index, ops| {
                        probes.push(ops);
                        Ok([2.0, 32.0, last_ms][index as usize])
                    })
                    .unwrap();
                assert_eq!(probes, [1, 16, 32]);
                assert_eq!(plan.probe_ops, 49);
                assert_eq!(plan.operations, expected, "{}", shape.key);
                assert!(!plan.limited);
                assert_eq!(
                    tail_summary(plan.operations, 5, &[0.5; 5]).is_ok(),
                    expected >= 100
                );
            }
        }
    }

    #[test]
    fn calibration_and_all_phases_fit_the_previous_profile_envelopes() {
        let module = StorageMixed::new();
        for (profile, mib) in [
            (Profile::Quick, 6848),
            (Profile::Standard, 11948),
            (Profile::Deep, 26048),
            (Profile::Endurance, 6848),
        ] {
            let mut params = ModuleParams::for_profile(profile);
            params.facts.free_scratch_bytes = Some(1 << 40);
            let envelope = module.estimated_write_volume_bytes(&params);
            assert_eq!(envelope, mib << 20);
            let mut max_written = PREFERRED_FIXTURE_BYTES;
            for shape in WORKLOADS {
                let limit = shape.operation_limit(params.target_rep_ms);
                let depth = shape.queue_depth as u64;
                let mut probe_ops = 0;
                let plan = calibrate_batches(
                    shape,
                    params.target_rep_ms,
                    &NullReporter::default(),
                    |_, ops| {
                        assert!(ops > 0 && ops.is_multiple_of(depth));
                        probe_ops += ops;
                        Ok(0.0) // an infinitely fast synthetic device
                    },
                )
                .unwrap();
                assert_eq!(plan.operations, limit);
                assert!(plan.limited);
                assert_eq!(probe_ops, plan.probe_ops);
                assert!(plan.probe_ops <= limit);
                assert!(limit.is_multiple_of(depth));
                if shape.access.writes() {
                    let repetitions = u64::from(params.warmup_reps + params.measured_reps);
                    let ops = RAMP_OPS.min(limit) + probe_ops + plan.operations * repetitions;
                    max_written += ops * shape.access.block_bytes() as u64;
                }
            }
            assert!(
                max_written <= envelope,
                "{profile}: {max_written} > {envelope}"
            );
        }
        assert!(!fits_space(MIN_FIXTURE_BYTES, Some(FREE_MARGIN)));
        assert!(fits_space(
            MIN_FIXTURE_BYTES,
            Some(FREE_MARGIN + MIN_FIXTURE_BYTES)
        ));
        assert!(!fits_space(PREFERRED_FIXTURE_BYTES, Some(8 << 30)));
    }

    #[test]
    fn the_direct_io_probe_never_retries_a_short_read() {
        for n in [0, 512, SMALL_BLOCK / 2, SMALL_BLOCK - 1] {
            let mut calls = 0;
            let error = probe_direct_read(|| {
                calls += 1;
                if calls == 1 {
                    Ok(n)
                } else {
                    Err(rustix::io::Errno::INVAL.into())
                }
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            assert_eq!(calls, 1);
        }
        let mut called = false;
        probe_direct_read(|| {
            if std::mem::replace(&mut called, true) {
                Ok(SMALL_BLOCK)
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        })
        .unwrap();
        for errno in [
            rustix::io::Errno::INVAL,
            rustix::io::Errno::OPNOTSUPP,
            rustix::io::Errno::IO,
        ] {
            let error = probe_direct_read(|| Err(errno.into())).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno.raw_os_error()));
        }
    }

    #[test]
    fn a_missing_or_unresolved_rank_withholds_the_whole_series() {
        const NS_IN_MS: f64 = 0.000_001;
        assert_eq!(
            tail_summary(100, 5, &[NS_IN_MS; 5]).unwrap().median,
            NS_IN_MS
        );
        assert!(tail_summary(99, 5, &[0.1; 5]).is_err());
        assert!(tail_summary(100, 5, &[0.1; 4]).is_err());
        for lost in [0.0, f64::NAN, f64::INFINITY, -1.0] {
            let mut tails = [0.1; 5];
            tails[3] = lost;
            assert!(tail_summary(100, 5, &tails).is_err());
        }
    }

    #[test]
    fn failed_probe_is_never_retried_and_never_yields_a_workload() {
        let mut calls = 0;
        let result = calibrate_batches(&WORKLOADS[1], 200, &NullReporter::default(), |_, _| {
            calls += 1;
            Err(io::Error::other("synthetic I/O error"))
        });
        assert_eq!(calls, 1);
        assert!(matches!(result, Err(ModuleError::Workload(_))));
    }

    struct CancelAfter(std::sync::Mutex<usize>);

    impl ModuleReporter for CancelAfter {
        fn is_cancelled(&self) -> bool {
            let mut remaining = self.0.lock().unwrap();
            if *remaining == 0 {
                return true;
            }
            *remaining -= 1;
            false
        }
        fn sample(&self, _: &str, _: &str, _: u32, _: bool, _: f64, _: f64, _: f64) {}
        fn warn(&self, _: Warning) {}
    }

    #[test]
    fn cancellation_interrupts_fill_and_the_operations_inside_a_batch() {
        let scratch = Scratch::new("stop");
        let result = Fixture::create(&scratch.0, 2 * LARGE_BLOCK as u64, &CancelAfter(2.into()));
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::Interrupted));
        assert!(std::fs::read_dir(&scratch.0).unwrap().next().is_none());
        let fixture =
            Fixture::create(&scratch.0, SMALL_BLOCK as u64, &NullReporter::default()).unwrap();
        let control = CancelAfter(2.into());
        let batch = Batch {
            fixture: &fixture,
            workload: &WORKLOADS[4],
            reporter: &control,
            index: 4,
            phase: Phase::Repetition,
            attempt: 0,
        };
        assert_eq!(batch.run(4).unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(control.is_cancelled());
        // The first write completed. A subsequent write to this one-block
        // fixture would have replaced its generation-zero stamp.
        let mut block = AlignedBuffer::new(SMALL_BLOCK, 0);
        fixture.file.read_exact_at(block.as_mut_slice(), 0).unwrap();
        let mut expected = [0; 16];
        stamp_write(&mut expected, stream_seed(4, Phase::Repetition, 0, 0), 0, 0);
        assert_eq!(&block.as_slice()[..16], &expected);
    }

    #[test]
    fn each_synchronous_job_owns_one_stripe_and_incomplete_batches_are_rejected() {
        let scratch = Scratch::new("stripes");
        let reporter = NullReporter::default();
        let fixture =
            Fixture::create(&scratch.0, (SMALL_BLOCK * DEEP_QUEUE) as u64, &reporter).unwrap();
        let batch = Batch {
            fixture: &fixture,
            workload: &WORKLOADS[5],
            reporter: &reporter,
            index: 5,
            phase: Phase::Repetition,
            attempt: 0,
        };
        assert!(batch.run(1).is_err());
        assert!(batch.run(17).is_err());
        let result = batch.run(16).unwrap();
        assert_eq!((result.ops, result.writes), (16, 16));
        let mut block = AlignedBuffer::new(SMALL_BLOCK, 0);
        let mut seeds = std::collections::BTreeSet::new();
        for worker in 0..DEEP_QUEUE {
            let offset = (worker * SMALL_BLOCK) as u64;
            fixture
                .file
                .read_exact_at(block.as_mut_slice(), offset)
                .unwrap();
            let mut expected = [0; 16];
            stamp_write(
                &mut expected,
                stream_seed(5, Phase::Repetition, 0, worker),
                0,
                offset,
            );
            assert_eq!(&block.as_slice()[..16], &expected);
            for phase in [Phase::Ramp, Phase::Probe, Phase::Repetition] {
                for attempt in 0..3 {
                    assert!(seeds.insert(stream_seed(5, phase, attempt, worker)));
                }
            }
        }
    }

    fn partition(capacity: u64) -> ScratchMount {
        serde_json::from_value(serde_json::json!({
            "filesystem":"ext4", "mount_options":["relatime","rw"], "super_options":["rw"],
            "device":{"name":"vda","disk_bytes":8_u64 << 30,"partition":1,
                      "start_bytes":1 << 20,"size_bytes":capacity}
        }))
        .unwrap()
    }

    #[test]
    fn partition_capacity_is_an_upper_bound_on_available_space() {
        for (fixture, required) in [(292_u64 << 20, 2340_u64 << 20), (512 << 20, 4096 << 20)] {
            assert_eq!(
                bind_extent(partition(required), fixture),
                partition(required)
            );
            let small = partition(required - 512);
            assert_eq!(bind_extent(small.clone(), fixture), small.without_device());
        }
    }

    #[test]
    fn a_hotplug_or_inventory_gap_cannot_create_an_inconsistent_bundle() {
        let mount = partition(4 << 30);
        let disk = ("vda".to_string(), 8_u64 << 30);
        let valid = [disk.clone(), ("vdb".into(), disk.1)];
        let bind = |disks: &[(String, u64)]| {
            let mut params = ModuleParams::for_profile(Profile::Quick);
            params.scratch_disks = disks.into();
            bind_to_inventory(mount.clone(), &params)
        };
        assert_eq!(bind(&valid), mount);
        for devices in [
            vec![],
            vec![("vdb".into(), disk.1)],
            vec![("vda".into(), 0)],
            vec![("vda".into(), disk.1 / 2)],
            vec![disk.clone(), disk.clone()],
            vec![disk.clone(), ("vda".into(), 1)],
        ] {
            assert_eq!(bind(&devices), mount.clone().without_device());
        }
    }

    #[test]
    fn a_changed_policy_or_a_conflicting_memory_probe_cannot_be_bound() {
        let mount = |name: &str, atime: &str| {
            serde_json::from_value::<ScratchMount>(serde_json::json!({
            "filesystem":name, "mount_options":[atime,"rw"], "super_options":["rw"], "device":null
        })).unwrap()
        };
        let original = mount("ext4", "relatime");
        let changed = mount("ext4", "noatime");
        let tmp = mount("tmpfs", "noatime");
        assert_eq!(stable_mount(&original, &original, None), Some(&original));
        assert!(stable_mount(&original, &changed, None).is_none());
        assert!(stable_mount(&original, &original, Some("tmpfs")).is_none());
        assert!(stable_mount(&tmp, &tmp, None).is_none());
        assert_eq!(stable_mount(&tmp, &tmp, Some("tmpfs")), Some(&tmp));
    }
    #[test]
    fn seven_repetitions_use_the_midpoint_of_each_outer_pair() {
        let samples = [2.0, 8.0, 5.0, 5.0, 5.0, 1.0, 3.0];
        assert_eq!(
            short_run_retention_ratio(&samples, Direction::HigherIsBetter),
            Some(0.4)
        );
        assert_eq!(
            short_run_retention_ratio(&samples, Direction::LowerIsBetter),
            Some(2.5)
        );
    }

    // --- statistics --------------------------------------------------------

    #[test]
    fn the_median_of_per_repetition_p99_values_can_differ_from_a_pooled_p99() {
        let mut pooled = Vec::new();
        let mut tails = Vec::new();
        for rep in 0..5 {
            let mut observations = [1.0; 100];
            if rep < 2 {
                observations[..4].fill(100.0);
            }
            pooled.extend(observations);
            tails.push(percentile(&mut observations, TAIL_PERCENTILE).unwrap());
        }
        assert_eq!(tails, [100.0, 100.0, 1.0, 1.0, 1.0]);
        assert_eq!(summarize(&tails).unwrap().median, 1.0);
        assert_eq!(percentile(&mut pooled, TAIL_PERCENTILE), Some(100.0));
    }

    #[test]
    fn extra_quantiles_use_the_same_observed_latencies_and_have_a_sample_floor() {
        for n in [0, 1, 2, 19, 20, 21, 99, 100, 999, 1000, 1001, 2000, 2001] {
            let times: Vec<f64> = (1..=n).map(|i| i as f64).collect();
            let points = diagnostic_quantiles(&times);
            let expected: Vec<usize> = [500_usize, 950, 999]
                .into_iter()
                .filter(|&p| (p * n).div_ceil(1000) < n)
                .collect();
            assert_eq!(points.len(), expected.len());
            for (point, p) in points.iter().zip(expected) {
                let rank = (p * n).div_ceil(1000);
                assert_eq!(point["permille"], p);
                assert_eq!(point["rank"], rank);
                assert_eq!(point["value_ms"], rank as f64);
                assert_eq!(point["less"], rank - 1);
                assert_eq!(point["equal"], 1);
            }
        }
        let ties = diagnostic_quantiles(&[0.02; 1000]);
        assert_eq!(ties.len(), 3);
        assert!(ties.iter().all(|p| p["less"] == 0 && p["equal"] == 1000));
    }

    #[test]
    fn percentiles_report_an_observation_not_an_interpolation() {
        let mut values: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        assert_eq!(percentile(&mut values, 99.0), Some(99.0));
        assert_eq!(percentile(&mut values, 50.0), Some(50.0));
        assert_eq!(percentile(&mut values, 100.0), Some(100.0));
        assert_eq!(percentile(&mut [], 99.0), None);
        assert_eq!(percentile(&mut [7.0], 99.0), Some(7.0));
    }

    #[test]
    fn fixture_blocks_are_distinct_and_not_a_repeated_compression_pattern() {
        let scratch = Scratch::new("distinct-corpus");
        let fixture = Fixture::create(&scratch.0, 2 * LARGE_BLOCK as u64, &NullReporter::default())
            .expect("fixture");
        let mut buffer = AlignedBuffer::new(2 * LARGE_BLOCK, 0);
        fixture
            .file
            .read_exact_at(buffer.as_mut_slice(), 0)
            .expect("read fixture");
        let bytes = buffer.as_slice();

        assert_ne!(
            &bytes[..LARGE_BLOCK],
            &bytes[LARGE_BLOCK..],
            "the old workload repeated one MiB across the entire fixture"
        );
        let (regions, remainder) = bytes.as_chunks::<SMALL_BLOCK>();
        assert!(remainder.is_empty());
        let blocks: std::collections::BTreeSet<_> = regions.iter().collect();
        assert_eq!(
            blocks.len(),
            bytes.len() / SMALL_BLOCK,
            "every 4 KiB deduplication region must carry distinct data"
        );
    }

    #[test]
    fn measured_writes_change_every_deduplication_region() {
        let mut buffer = AlignedBuffer::new(2 * SMALL_BLOCK, 0);
        let mut rng = SplitMix64::new(7);
        fill_random(buffer.as_mut_slice(), &mut rng);

        stamp_write(buffer.as_mut_slice(), 11, 0, 0);
        let first = buffer.as_slice().to_vec();
        stamp_write(buffer.as_mut_slice(), 11, 1, 0);
        let second = buffer.as_slice();

        let (before_blocks, before_tail) = first.as_chunks::<SMALL_BLOCK>();
        let (after_blocks, after_tail) = second.as_chunks::<SMALL_BLOCK>();
        assert!(before_tail.is_empty() && after_tail.is_empty());
        assert_eq!(before_blocks.len(), after_blocks.len());
        for (before, after) in before_blocks.iter().zip(after_blocks) {
            assert_ne!(
                &before[..16],
                &after[..16],
                "rewriting a region must not present the same deduplication hash input"
            );
        }
        assert_ne!(&second[..16], &second[SMALL_BLOCK..SMALL_BLOCK + 16]);
    }

    #[test]
    fn tail_quantiles_retain_auditable_per_repetition_samples() {
        let sources = vec![
            MetricSample {
                rep: 0,
                value: 100.0,
                duration_ms: 5.0,
                warmup: true,
            },
            MetricSample {
                rep: 1,
                value: 101.0,
                duration_ms: 20.0,
                warmup: false,
            },
            MetricSample {
                rep: 2,
                value: 102.0,
                duration_ms: 21.0,
                warmup: false,
            },
        ];
        let retained = tail_samples(&sources, &[0.4, 0.9]);

        assert_eq!(retained.len(), 2);
        assert_eq!(retained[0].rep, 0);
        assert_eq!(retained[1].rep, 1);
        assert_eq!(retained[0].value, 0.4);
        assert_eq!(retained[1].value, 0.9);
        assert_eq!(retained[1].duration_ms, 21.0);
        assert!(retained.iter().all(|sample| !sample.warmup));
    }

    #[test]
    fn short_run_retention_detects_a_run_that_slowed_down() {
        // Opening fast, ending slow.
        let burst = [1000.0, 1000.0, 990.0, 500.0, 300.0, 280.0];
        let ratio = short_run_retention_ratio(&burst, Direction::HigherIsBetter).expect("ratio");
        assert!(
            ratio < STEADY_STATE_FLOOR,
            "ratio {ratio} should trip the floor"
        );

        let steady = [500.0, 505.0, 498.0, 502.0, 499.0, 501.0];
        let ratio = short_run_retention_ratio(&steady, Direction::HigherIsBetter).expect("ratio");
        assert!((ratio - 1.0).abs() < 0.05, "steady run gave {ratio}");

        // Too few repetitions to say anything.
        assert!(short_run_retention_ratio(&[1.0, 2.0, 3.0], Direction::HigherIsBetter).is_none());

        // The `quick` profile measures five repetitions, and the signal has to
        // work there: it is the profile most people run. Regression - the floor
        // used to be six, so short-run retention was silently absent by default.
        let quick_burst = [1000.0, 900.0, 700.0, 400.0, 250.0];
        let ratio = short_run_retention_ratio(&quick_burst, Direction::HigherIsBetter)
            .expect("five reps must produce a ratio");
        assert!(
            ratio < STEADY_STATE_FLOOR,
            "five-rep ratio {ratio} should trip the floor"
        );
        assert!(short_run_retention_ratio(
            &[500.0, 500.0, 500.0, 500.0],
            Direction::HigherIsBetter
        )
        .is_some());
    }

    /// The one write-shaped workload whose numbers grow as the device gets
    /// worse. A direction-blind `last / first` reports its degradation as a
    /// 400% improvement and its improvement as a validation failure - both
    /// exactly backwards, and both silent.
    #[test]
    fn short_run_retention_is_direction_adjusted_for_fsync_latency() {
        // The direction is known even when the cause is unknown.
        let degrading = [0.4, 0.4, 0.42, 1.5, 1.6, 1.7];
        let ratio = short_run_retention_ratio(&degrading, Direction::LowerIsBetter).expect("ratio");
        assert!(
            ratio < STEADY_STATE_FLOOR,
            "fsync latency that quadrupled must read as retaining a quarter, got {ratio}"
        );

        // ...and a device that settles *faster* than it started has not
        // degraded, so it must not be reported as having failed validation.
        let improving = [1.6, 1.6, 1.5, 0.42, 0.4, 0.4];
        let ratio = short_run_retention_ratio(&improving, Direction::LowerIsBetter).expect("ratio");
        assert!(
            ratio > 1.0,
            "a device that got faster cannot be degraded for it, got {ratio}"
        );

        // The `writes()` set that gates the check really does include the
        // inverted metric, which is why the adjustment is not optional.
        assert!(Access::Fsync.writes());
        assert_eq!(
            WORKLOADS
                .iter()
                .find(|w| w.access == Access::Fsync)
                .map(|w| w.direction),
            Some(Direction::LowerIsBetter)
        );
    }

    #[test]
    fn aligned_buffers_really_are_aligned() {
        for len in [ALIGN, SMALL_BLOCK, LARGE_BLOCK] {
            let buffer = AlignedBuffer::new(len, 0);
            assert!(
                buffer.is_aligned(),
                "len {len} produced an unaligned buffer"
            );
            assert_eq!(buffer.as_slice().len(), len);
        }
    }

    // --- end to end --------------------------------------------------------

    /// The full path against a real filesystem.
    ///
    /// Whether this host offers `O_DIRECT` is not something the test can
    /// require - a container on overlayfs or tmpfs will not - so it asserts the
    /// module is *honest* about which mode it used rather than asserting a mode.
    #[test]
    fn a_full_run_produces_every_metric_and_discloses_its_io_mode() {
        let scratch = Scratch::new("full");
        let module = StorageMixed::new();
        let output = module
            .run(&fast_params(&scratch), &NullReporter::default())
            .expect("run");

        let keys: Vec<&str> = output.metrics.iter().map(|m| m.key.as_str()).collect();
        for expected in [
            "sequential_read.qd1",
            "sequential_write.qd1",
            "random_read_4k.qd1",
            "random_read_4k.qd16",
            "random_write_4k.qd1",
            "random_write_4k.qd16",
            "random_mixed_4k.qd16",
            "latency_fsync.mean",
        ] {
            assert!(keys.contains(&expected), "missing `{expected}` in {keys:?}");
        }

        for metric in &output.metrics {
            assert!(
                metric.value > 0.0 && metric.value.is_finite(),
                "{} produced {}",
                metric.key,
                metric.value
            );
            assert!(!metric.unit.is_empty());
            let expected = if metric.key.starts_with("latency_") {
                Direction::LowerIsBetter
            } else {
                Direction::HigherIsBetter
            };
            assert_eq!(metric.direction, expected, "{}", metric.key);

            if metric.tail_quantile {
                assert_eq!(
                    metric.samples.len(),
                    metric.summary.n,
                    "{} must retain one observation per summarized repetition",
                    metric.key
                );
                assert!(metric.samples.iter().all(|sample| !sample.warmup));
                assert!(
                    metric
                        .outliers
                        .iter()
                        .all(|index| *index < metric.samples.len()),
                    "{} has an outlier index without a retained sample",
                    metric.key
                );
            }
        }

        let plan = &output.context["plan"];
        let direct = plan["direct_io"].as_bool().expect("direct_io");
        assert!(plan["fixture_bytes"].as_u64().expect("bytes") >= MIN_FIXTURE_BYTES);
        if !direct {
            assert!(
                output
                    .warnings
                    .iter()
                    .any(|w| w.code == WarningCode::ValidationFailed && w.metric_key.is_none()),
                "a buffered fallback must be disclosed, not passed off as a device measurement"
            );
        }
        assert!(output.context.contains_key("calibration"));
        assert!(output.context.contains_key("short_run_retention_ratio"));
        assert!(output.context.contains_key("scratch_mount"));
        if !output.context["scratch_mount"].is_null() {
            let mount: ScratchMount =
                serde_json::from_value(output.context["scratch_mount"].clone()).unwrap();
            assert!(mount.is_canonical());
            assert_eq!(output.context["filesystem"], mount.filesystem);
        }

        // And the disk is left as it was found.
        assert!(!scratch.0.join(FIXTURE_NAME).exists());
    }

    #[test]
    fn cancellation_is_honoured_and_still_cleans_up() {
        let scratch = Scratch::new("cancel");
        let module = StorageMixed::new();
        let reporter = NullReporter::default();
        reporter.cancel();

        assert!(matches!(
            module.run(&fast_params(&scratch), &reporter),
            Err(ModuleError::Cancelled)
        ));
        assert!(
            !scratch.0.join(FIXTURE_NAME).exists(),
            "a cancelled run must not leave its fixture behind"
        );
    }
}
