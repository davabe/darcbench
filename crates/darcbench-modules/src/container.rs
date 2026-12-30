//! The container-based module isolation tier.
//!
//! Phase 4 measures databases and CMS stacks, and its absolute requirement is
//! that DARCBench **never touches a production database**. The roadmap's exit
//! criterion is that every database module *creates and destroys its own
//! instance*, and this is how: a container the agent starts, loads, and
//! removes, with nothing of the host inside it.
//!
//! # Why this is not "just shell out to docker"
//!
//! Running a container means executing a binary the operator installed and
//! handing it an argument vector. Both halves are dangerous and are handled
//! separately.
//!
//! **The binary** goes through [`crate::runtime_exec`], the layer
//! `docs/adr/0013-executing-a-discovered-runtime.md` built for the runtime
//! modules: a compile-time path allow-list, an ownership check on the binary
//! *and every ancestor directory*, a cleared environment and a hard timeout.
//! The agent frequently runs as root on shared hosts, so executing "whatever
//! `docker` resolves to on `PATH`" hands root to whoever last wrote to a
//! directory on it - and a container runtime is a particularly bad thing to
//! hand over, since anything that can run containers can mount the host root.
//!
//! **The argument vector** is built by [`run_args`], which is a pure function
//! over a fixed set of constants and a run id. That makes the dangerous
//! properties testable without a daemon, and they are tested:
//!
//! | Property | Why | Test |
//! |---|---|---|
//! | No host path is ever passed | A `-v /:/host` is a root shell | `no_host_path_can_reach_the_argument_vector` |
//! | Ports publish to `127.0.0.1` only | Otherwise a benchmark database is on the network | `a_published_port_is_never_reachable_off_this_machine` |
//! | Images are pinned by digest | A tag is mutable; T-SUPPLY | `every_allowed_image_is_pinned_by_digest` |
//! | Removal is filtered by our own label | So DARCBench cannot delete the operator's containers | `only_containers_this_agent_labelled_can_be_removed` |
//! | Data lives on tmpfs | Nothing survives the run, and no host disk is written | `the_data_directory_is_a_tmpfs_that_cannot_outlive_the_run` |
//!
//! # The image allow-list, and why it was empty for two commits
//!
//! [`ALLOWED_IMAGES`] is the same shape as `network_endpoints`' host table: a
//! compile-time list, each entry justified, with no way to add one at runtime.
//! Every entry is pinned to a digest resolved against a real registry. The
//! table carried its two entries unpinned for as long as this project had no
//! host with a container daemon, because inventing a `sha256:` string would
//! have been writing a security control that cannot work.
//!
//! `Image` cannot be constructed outside this module, and
//! [`Image::from_allow_list`] is the only way to obtain one - so a module that
//! wants MariaDB must add a digest-pinned entry here, and a test refuses the
//! table if any entry names a tag.
//!
//! # Cleanup after a crash
//!
//! A shared label does not prove that another agent has stopped. Each module
//! gets a fresh random label and removes only its own resources. Unconfirmed
//! cleanup stops further work, preserves that label and allows other cleanup
//! attempts to continue. SIGKILL, abort, or an unavailable daemon can still
//! leave labelled resources behind.
//! An operator must verify that their owner has stopped before removing them.

use crate::module::{ModuleError, ModuleOutput, ModuleReporter};
use darcbench_protocol::metrics::{Warning, WarningCode};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::runtime_exec::{self, ContainerClient, ExecError, Interpreter};

mod credentials;
pub(crate) mod disclosure;
mod limits;
mod podman;
pub(crate) mod space;
use credentials::Credentials;
use darcbench_inventory::ContainerLimits;
pub use space::StoragePlan;

/// Container runtimes this agent will execute, in preference order.
///
/// Docker first because it is what is installed on the hosts this product
/// targets. Rootless paths under a user's home are deliberately absent for the
/// same reason `node.runtime` omits nvm: a runtime binary a non-root user can
/// rewrite is a runtime binary that fails the safe-path check anyway, and
/// listing it would produce a confusing rejection instead of an honest
/// "not found".
const RUNTIMES: &[&str] = &[
    "/usr/bin/docker",
    "/usr/local/bin/docker",
    "/usr/bin/podman",
    "/usr/local/bin/podman",
];

const OWNER_KEY: &str = "com.getdarc.darcbench.run";
const TASK_LIMIT: u64 = 512;
pub(crate) const LIMITS_REQUIREMENT: &str = "Local process and cgroup visibility, with memory, swap and PID controls available for container launches";

/// Tmpfs size for the service's data directory.
///
/// Sized for the largest dataset any module here builds: `database.oltp` at
/// pgbench scale 10 occupies about 324 MiB after its indexes, and grows to
/// roughly 360 MiB once a write phase has cycled some WAL.
const TMPFS_SIZE_BYTES: u64 = 512 * 1024 * 1024;

/// What the service itself may use, on top of its data.
///
/// PostgreSQL's default `shared_buffers` is 128 MiB, and eight `pgbench`
/// backends and their client add most of the rest. Measured peak for the
/// heaviest phase this suite runs is 507 MiB of the total below.
const SERVICE_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

/// Memory ceiling for a sandboxed service: its data plus its working set.
///
/// **These are one budget, not two, and that is the whole reason this is
/// computed rather than written.** A tmpfs lives in the page cache and its
/// pages are charged to the cgroup that faults them in, so every byte of the
/// data directory is a byte of the memory limit. The two constants above were
/// once independent and both `512m`, which read as "half a gig of disk and
/// half a gig of RAM" and meant "half a gig, and the database may have
/// whatever the dataset does not want".
///
/// It did not want much. `database.oltp` built a 324 MiB dataset and was
/// OOM-killed part-way through its first write phase — `server process was
/// terminated by signal 9`, then automatic recovery, then every later phase
/// refused. What the module published from that was two throughput figures,
/// one of them from a phase that had died half-way through, and silence about
/// the other four metrics. A benchmark that reports a number for a database
/// that was being killed while it was measured is worse than one that reports
/// nothing.
///
/// The ceiling still exists and still matters — a runaway container must not
/// take the host down, because a benchmark that causes an outage is a failure
/// however accurate its numbers are. It is now set to what the workload was
/// measured to need rather than to a round number that sounded safe.
fn memory_limit() -> String {
    format!("{}b", TMPFS_SIZE_BYTES + SERVICE_MEMORY_BYTES)
}

/// The same figure, for a module declaring its footprint to preflight.
///
/// A container's memory is memory on the host, so a module that provisions one
/// must say so before the operator agrees to the run.
pub const fn sandbox_memory_budget_bytes() -> u64 {
    TMPFS_SIZE_BYTES + SERVICE_MEMORY_BYTES
}

/// How long the runtime gets to answer a control command.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a container gets to start serving before it is given up on.
const READY_TIMEOUT: Duration = Duration::from_secs(90);

/// How long the published port gets to accept a connection, per attempt.
///
/// Only a reachability check, not a readiness signal — see
/// [`Sandbox::wait_ready`]. Short because a loopback connect either succeeds
/// at once or is refused at once, and a longer value would only slow down the
/// loop that surrounds it.
const READY_POLL: Duration = Duration::from_millis(200);

/// Gap between passes of the readiness loop.
///
/// Every check in that loop is now a round trip to the daemon, so the cadence
/// is the loop's cost. One second bounds the wasted wait on a container that
/// dies at startup to about a second, which is the point, without making the
/// waiting itself into load on the machine under measurement.
const LIVENESS_POLL: Duration = Duration::from_secs(1);

/// How long a readiness probe gets before it is treated as "not ready".
///
/// Short, and shorter than [`CONTROL_TIMEOUT`] on purpose. A probe is asked
/// again a second later, so a slow one costs nothing but a wait — where a
/// probe that hung for the full control timeout would stall the readiness loop
/// it is supposed to drive.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------

/// An image this agent is permitted to run.
///
/// The fields are private and there is no public constructor, so an `Image`
/// can only come from [`ALLOWED_IMAGES`]. That is the point: a caller cannot
/// assemble one from a string, so there is no path from configuration, an HTTP
/// request or a command line to "run this image".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image {
    /// Short name a module asks for, e.g. `mariadb`.
    key: &'static str,
    /// What will actually be run, if anything.
    pin: Pin,
    /// Publish this port on host loopback. Zero keeps the service private.
    service_port: u16,
    /// Directory inside the container that must be writable, mounted tmpfs.
    data_dir: &'static str,
    /// The uid and gid of the image's own service account.
    ///
    /// The container is started *as* this account rather than as root, so the
    /// entrypoint never holds the privileges it would otherwise drop. See
    /// [`run_args`] for why that is the fix rather than granting capabilities
    /// back.
    ///
    /// It is a property of the pinned digest, not of the image name — which is
    /// the second reason the digest is pinned. `every_allowed_image_runs_as_a_
    /// service_account` is what stops a future entry defaulting to root.
    run_as: (u32, u32),
    /// Approximate uncompressed size for operators preloading this image.
    download_bytes: u64,
    /// Whether [`Self::data_dir`] is mounted as a tmpfs.
    ///
    /// True everywhere but WordPress. A tmpfs is visible to exactly one
    /// container, and `wordpress.*` needs a second one - WP-CLI - to see the
    /// same files. So that entry falls back to the image's own declared volume,
    /// which lives in the daemon's storage on a host filesystem, and the module
    /// discloses it exactly as `deployment.container` discloses its build.
    data_on_tmpfs: bool,
    /// Kernel parameters set for this container's namespaces.
    ///
    /// Empty for almost everything. Where it is not, it is because the
    /// alternative was granting a capability - see the `wordpress` entry.
    sysctls: &'static [&'static str],
    /// A command run *inside* the container that exits zero once the service
    /// is actually serving.
    ///
    /// See [`Sandbox::wait_ready`] for why a connect from the host is not one.
    /// A fixed argv of constants, like everything else this module runs.
    ready_probe: &'static [&'static str],
    /// Why this image is on the list. Read by a human reviewing the table.
    justification: &'static str,
}

/// Whether an allow-list entry can actually be run.
///
/// A digest has to be resolved against a real registry. On a machine with no
/// container daemon and no registry access - a sandbox, an air-gapped build
/// host, this one - there is no honest way to produce one, and writing a
/// plausible-looking `sha256:` string would be shipping a security control
/// that cannot work.
///
/// So the table carries entries that are declared but not yet pinned, and the
/// type makes them unlaunchable rather than trusting a future reader to
/// notice. A module that asks for a [`Pin::Pending`] image gets
/// [`ContainerError::ImageNotPinned`] and reports itself as not measured -
/// which is the same outcome as a missing container runtime, and it is the
/// correct one: an unpinned image is an unknown image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pin {
    /// A digest resolved against a registry. `repo@sha256:...`.
    Pinned(&'static str),
    /// Declared, not yet pinned. Carries the tag the digest must be resolved
    /// *from*, so whoever pins it does not have to guess which version this
    /// module was written against.
    Pending {
        /// e.g. `postgres:17.2-bookworm`.
        resolve_from: &'static str,
        /// Why it is not pinned yet, in a sentence an operator can read.
        blocked_by: &'static str,
    },
}

/// The official PostgreSQL 17 image stores the cluster and the temporary
/// pgbench logs on this private tmpfs.
pub(crate) const POSTGRES_DATA_DIR: &str = "/var/lib/postgresql/data";

/// Every image DARCBench may run.
///
/// Two entries, both resolved against Docker Hub on 2026-08-14 on the first
/// host this project had with a container daemon. Until then the table carried
/// them as [`Pin::Pending`], because a `sha256:` string that was not resolved
/// against a registry is a security control that cannot work.
///
/// The rules for adding one, enforced by the tests below:
///
/// * **Pinned by digest.** `mariadb@sha256:...`, never `mariadb:11.4`. A tag
///   is a mutable pointer, so a tag-pinned benchmark measures whatever the
///   publisher pushed last (T-SUPPLY), and two runs a month apart are not
///   comparable even though nothing in DARCBench changed.
/// * **Official or first-party only**, and the justification says which.
/// * **One entry per service**, not per version. A second version of the same
///   service is a comparability problem the scoring layer has to know about,
///   not a table row.
pub const ALLOWED_IMAGES: &[Image] = &[
    Image {
        key: "postgres",
        // `postgres:17-bookworm` as Docker Hub served it on 2026-08-14. The date
        // matters as much as the digest: a digest is a fact about a moment, and a
        // reader six months out needs to know which moment in order to judge
        // whether a newer one would change a measurement.
        pin: Pin::Pinned(
            "postgres@sha256:84560e3b9c6874893fc4e2854f5dc3e7c1a37bc9d1dfd7a8c641310ae22ba5ad",
        ),
        // The client and probe both run inside the container.
        service_port: 0,
        // The official image's `PGDATA`. Mounted tmpfs, so the database is created
        // fresh for every run and nothing it writes reaches a host disk.
        data_dir: POSTGRES_DATA_DIR,
        // `postgres:postgres` in the official image, both 999.
        run_as: (999, 999),
        // `-h 127.0.0.1` rather than the default socket, and it is the whole
        // point: `initdb` starts a temporary server during startup that listens
        // on the unix socket *only*, precisely so that nothing connects to a
        // database that is still being built. A probe over the socket would
        // report that one as ready.
        ready_probe: &["pg_isready", "-q", "-h", "127.0.0.1"],
        download_bytes: 156_190_575,
        data_on_tmpfs: true,
        sysctls: &[],
        justification:
            "The official PostgreSQL image, published by the PostgreSQL Docker Community. \
                    Chosen over a distribution package because the point of the container tier is \
                    that every machine measures the same server, and a distro package is whatever \
                    that distro shipped. It also carries `pgbench`, which is what makes an \
                    open-model OLTP measurement possible without this workspace growing a \
                    database driver.",
    },
    Image {
        key: "valkey",
        // `valkey/valkey:8-alpine` as Docker Hub served it on 2026-08-14.
        pin: Pin::Pinned(
            "valkey/valkey@sha256:a038175878d66b9d274fbf8be73c0305e93798b83917647f167e18cef3c71eec",
        ),
        service_port: 0,
        // Valkey's working directory in the official image. Mounted tmpfs, so an
        // RDB snapshot goes to RAM and nothing reaches a host disk.
        data_dir: "/data",
        // `valkey:valkey` in the official image. The gid is 1000, not 999 —
        // they differ, which is exactly why this is a pair per entry rather
        // than one number reused for both.
        run_as: (999, 1000),
        // Exits 1 and says so on a refused connection, which is what makes it
        // usable as a probe rather than merely as a command that runs.
        ready_probe: &["redis-cli", "-h", "127.0.0.1", "ping"],
        download_bytes: 17_456_505,
        data_on_tmpfs: true,
        sysctls: &[],
        justification: "The official Valkey image, published by the Valkey project. Valkey rather \
                    than Redis because it is the fork the major distributions and cloud providers \
                    moved to after the 2024 licence change, and because its image is \
                    BSD-licensed throughout. It carries `redis-benchmark` and `redis-cli`, which \
                    is what makes a cache measurement possible without this workspace growing a \
                    RESP client.",
    },
    Image {
        key: "busybox",
        // `busybox:stable-musl` as Docker Hub served it on 2026-08-14.
        pin: Pin::Pinned(
            "busybox@sha256:3c6ae8008e2c2eedd141725c30b20d9c36b026eb796688f88205845ef17aa213",
        ),
        // Above 1024, because the container is not root and cannot bind below it.
        service_port: 8080,
        // Empty, and that is the point: `httpd` serving an empty tmpfs answers
        // every request with a 404, which is a response from a running server
        // and is all the health measurement needs. Putting a file in there
        // would take a bind mount, which this tier does not have and will not
        // get.
        data_dir: "/srv",
        // `nobody`, which exists in the image. Nothing here needs an identity.
        run_as: (65534, 65534),
        // An in-container TCP connect, which is a true readiness signal where
        // the same connect from the host is not - inside the container there is
        // no userland proxy to answer it. `wget` would be the obvious probe and
        // is wrong: it exits non-zero on the 404 that proves the server is up.
        ready_probe: &["nc", "-z", "127.0.0.1", "8080"],
        download_bytes: 877_398,
        data_on_tmpfs: true,
        sysctls: &[],
        justification:
            "The official BusyBox image, and the only entry here that is not a service under \
             measurement. `deployment.container` uses it to measure what starting a container \
             costs on this machine, which needs an image with something runnable in it and wants \
             that something to be as close to nothing as possible: 877 KB, one static multi-call \
             binary, no init system, no package manager and no runtime to warm up. A heavier base \
             would fold somebody else's start-up into a number that is supposed to describe the \
             machine. It carries `httpd`, which is what makes the health half measurable without \
             this workspace shipping a server into a container, and `nc`, which is what makes it \
             probeable.",
    },
    Image {
        key: "mariadb",
        // `mariadb:11` as Docker Hub served it on 2026-08-15.
        pin: Pin::Pinned(
            "mariadb@sha256:d9f7eb2637296652f24b484afd5d246f759f49f5babcadc6a9e344c9acb75fbf",
        ),
        service_port: 0,
        data_dir: "/var/lib/mysql",
        run_as: (999, 999),
        // `mariadb-admin ping` speaks the protocol rather than opening a
        // socket, which matters here more than usual: MariaDB accepts
        // connections during its own bootstrap and refuses to answer them.
        ready_probe: &["mariadb-admin", "ping", "-h", "127.0.0.1", "--silent"],
        download_bytes: 106_220_996,
        data_on_tmpfs: true,
        sysctls: &[],
        justification:
            "The official MariaDB image, published by the MariaDB Foundation. It is here for \
             `wordpress.*` rather than for a database module of its own: `database.oltp` measures \
             PostgreSQL because no open-model load tool ships in MariaDB's image, but WordPress \
             runs on MySQL-family databases and measuring it on anything else would be measuring a \
             stack nobody deploys. MariaDB rather than MySQL because it is what the WordPress \
             hosting market overwhelmingly ships.",
    },
    Image {
        key: "wordpress",
        // `wordpress:6-php8.3-apache` as Docker Hub served it on 2026-08-15.
        pin: Pin::Pinned(
            "wordpress@sha256:5d2c212561c4b5442ebc4d98933a9cbadcf3dee8888ed3fd9ed44667c27cc905",
        ),
        service_port: 80,
        // Apache's document root, and the one place in this table that is *not*
        // a tmpfs: `wordpress.*` needs a second container to see these files,
        // and a tmpfs is visible to exactly one. See the module for the
        // disclosure that costs.
        data_dir: "/var/www/html",
        // `www-data`, which Apache would drop to anyway. Starting as it means
        // the master process is never root either.
        run_as: (33, 33),
        // PHP rather than a shell test, and from *inside* rather than a
        // connect from the host, for the reason `wait_ready` records: the
        // runtime's userland proxy answers a host connect the moment the
        // container exists. This proves Apache is listening, which the image's
        // entrypoint only reaches after it has unpacked WordPress and written
        // `wp-config.php` - and WP-CLI run against a half-written one fails
        // with `Strange wp-config.php file`, which is exactly how this probe
        // came to exist.
        ready_probe: &["php", "-r", "exit(@fsockopen(\"127.0.0.1\", 80) ? 0 : 1);"],
        download_bytes: 266_322_653,
        data_on_tmpfs: false,
        // **The alternative was `--cap-add NET_BIND_SERVICE`, and this is the
        // same trade the PostgreSQL entry makes.** Apache listens on 80, a
        // non-root process may not bind below 1024, and the documented fix is
        // to hand the capability back. This instead moves the boundary: the
        // sysctl is namespaced to this container, grants no capability to
        // anything outside its private network namespace.
        sysctls: &["net.ipv4.ip_unprivileged_port_start=0"],
        justification:
            "The official WordPress image, Apache and PHP-FPM variant. The market research names \
             WordPress hosting as the segment this product is for, so this is the one workload \
             where measuring the real stack matters more than measuring a proxy for it. Pinned to \
             the Apache variant because it is what shared hosts run.",
    },
    Image {
        key: "wordpress-cli",
        // `wordpress:cli-php8.3` as Docker Hub served it on 2026-08-15.
        pin: Pin::Pinned(
            "wordpress@sha256:2b5e9d4d3e51909dca1aaa4732e9f5e5bf0377c2114dbd8ff39f060bff202586",
        ),
        // Never published. This image is only ever run to completion.
        service_port: 0,
        data_dir: "/tmp/darcbench-unused",
        run_as: (33, 33),
        ready_probe: &["true"],
        download_bytes: 69_069_790,
        data_on_tmpfs: true,
        sysctls: &[],
        justification:
            "The official WP-CLI image, from the same publisher as the WordPress image and \
             matching its PHP version. It is how content gets into the site: `wp eval-file` runs a \
             script against a fully loaded WordPress, so the fixture is inserted by WordPress's \
             own `wp_insert_post` rather than by SQL this workspace invented. The alternative was \
             `wp plugin install wordpress-importer`, which downloads an unpinned plugin from \
             wordpress.org at run time - a supply-chain dependency this table exists to refuse, \
             and one whose version would silently change what an import does.",
    },
];

impl Image {
    /// The only way to get an [`Image`].
    pub fn from_allow_list(key: &str) -> Option<&'static Image> {
        ALLOWED_IMAGES.iter().find(|image| image.key == key)
    }

    pub fn key(&self) -> &'static str {
        self.key
    }

    /// The reference to run, or the reason there is not one.
    pub fn reference(&self) -> Result<&'static str, ContainerError> {
        match self.pin {
            Pin::Pinned(reference) => Ok(reference),
            Pin::Pending {
                resolve_from,
                blocked_by,
            } => Err(ContainerError::ImageNotPinned {
                key: self.key,
                resolve_from,
                blocked_by,
            }),
        }
    }

    pub fn justification(&self) -> &'static str {
        self.justification
    }

    pub fn is_pinned(&self) -> bool {
        matches!(self.pin, Pin::Pinned(_))
    }

    /// Approximate image size. Modules never fetch an absent image.
    pub fn download_bytes(&self) -> u64 {
        self.download_bytes
    }
}

// ---------------------------------------------------------------------------
// The runtime
// ---------------------------------------------------------------------------

/// One isolated client configuration and resource namespace per module.
/// The parent is the host's sticky temporary directory. Never adopt an
/// existing directory, even if the random identifier were to collide.
struct Session {
    id: String,
    credentials: Credentials,
    home: PathBuf,
    // Shared by all sandboxes. A later successful removal cannot discharge
    // an earlier failure or reopen admission for this invocation.
    cleanup_failure: OnceLock<String>,
    checked_limits: OnceLock<ContainerLimits>,
    image_pending: AtomicBool,
    // Local recovery hint. Its name carries only the random resource label.
    marker: OnceLock<PathBuf>,
}

impl Session {
    fn create() -> std::io::Result<Self> {
        let mut bytes = [0u8; 16];
        let mut entropy = std::fs::File::open("/dev/urandom")?;
        entropy.read_exact(&mut bytes)?;
        let id = hex::encode(bytes);
        let (mut application, mut root) = ([0; 16], [0; 16]);
        entropy.read_exact(&mut application)?;
        entropy.read_exact(&mut root)?;
        let parent = Path::new("/tmp");
        let metadata = std::fs::symlink_metadata(parent)?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o1000 == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "expected a root-owned sticky /tmp",
            ));
        }
        let home = parent.join(format!("darcbench-container-{id}"));
        std::fs::DirBuilder::new().mode(0o700).create(&home)?;
        Ok(Self {
            id,
            credentials: Credentials::new(&application, &root),
            home,
            cleanup_failure: OnceLock::new(),
            checked_limits: OnceLock::new(),
            image_pending: AtomicBool::new(false),
            marker: OnceLock::new(),
        })
    }
}

impl Session {
    fn journal(&self, scratch: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        // Record the independent invocation ID before even the limits probe
        // can create resources. Never overwrite an existing recovery hint.
        let path = scratch.join(format!("{OWNER_KEY}={}", self.id));
        let marker = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        marker.sync_all()?;
        std::fs::File::open(scratch)?.sync_all()?;
        self.marker
            .set(path)
            .map_err(|_| std::io::Error::other("duplicate container session"))
    }
}

/// Decode only an exact recovery marker. A label does not authorize removal.
pub fn recovery_label(name: &str) -> Option<&str> {
    let id = name.strip_prefix(OWNER_KEY)?.strip_prefix('=')?;
    (id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(name)
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(path) = self.marker.get() {
            if self.cleanup_failure.get().is_none() {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[derive(Clone)]
pub struct Runtime<'a> {
    exec: Interpreter,
    server_version: String,
    client_paths: podman::Paths,
    session: Arc<Session>,
    reporter: &'a dyn ModuleReporter,
}

#[derive(Debug, thiserror::Error)]
pub enum ContainerError {
    #[error(
        "no container runtime was found among {candidates}. Database modules create and destroy \
         their own instance and will not use one already on this machine, so they are reported \
         as not measured rather than pointed at your server.{rejections}"
    )]
    NoRuntime {
        candidates: String,
        rejections: String,
    },
    #[error("{runtime} could not establish a usable local session. {detail}.")]
    RuntimeUnavailable { runtime: String, detail: String },
    #[error("`{key}` is not on the image allow-list, so it will not be run")]
    ImageNotAllowed { key: String },
    #[error(
        "the `{key}` image is declared but not pinned to a digest, so it will not be run and the \
         module is reported as not measured. Pin it by resolving `{resolve_from}` against a \
         registry and replacing `Pin::Pending` with `Pin::Pinned`. It is unpinned because: \
         {blocked_by}."
    )]
    ImageNotPinned {
        key: &'static str,
        resolve_from: &'static str,
        blocked_by: &'static str,
    },
    #[error("{runtime} could not launch the container. {detail}")]
    Start { runtime: String, detail: String },
    #[error("{0}")]
    Cleanup(String),
    #[error("publishing a service on loopback requires a verified Docker Engine version of at least 28.0.0. Older engines can expose the service to other hosts on the local network")]
    UnsafeLoopback,
    #[error("database passwords must come from the private service environment")]
    PrivateEnvironment,
    #[error("{0}")]
    PodmanStore(&'static str),
    #[error("could not verify the container's memory, swap and PID limits in local cgroups. Check controller delegation and process visibility before benchmarking")]
    UnverifiedLimits,
    #[error("cannot confirm writable capacity on the local container store. Check the engine data root, temporary directories, storage driver and mounts before retrying")]
    StorageUnknown,
    #[error("a workload filesystem needs {required_mib} MiB plus a 2 GiB reserve. Only {available_mib} MiB are available")]
    StorageSpace {
        required_mib: u64,
        available_mib: u64,
    },
    #[error("the container started but published no loopback port for {port}/tcp")]
    NoPort { port: u16 },
    #[error(
        "the container did not pass the readiness probe within {}s. Check the engine and resource limits locally",
        .waited.as_secs()
    )]
    NotReady {
        waited: Duration,
        /// Retained for API compatibility. Service logs are never collected.
        log: String,
    },
    #[error(
        "the container exited during startup with status {status} after {}s. Check the engine and resource limits locally",
        .waited.as_secs()
    )]
    Exited {
        status: String,
        waited: Duration,
        /// Retained for API compatibility. Service logs are never collected.
        log: String,
    },
    #[error("could not run {runtime}: {source}")]
    Exec {
        runtime: String,
        #[source]
        source: ExecError,
    },
}

impl From<ContainerError> for ModuleError {
    fn from(error: ContainerError) -> Self {
        match error {
            ContainerError::Exec {
                source: ExecError::Cancelled,
                ..
            } => Self::Cancelled,
            ContainerError::Cleanup(detail) => Self::Workload(detail),
            _ => Self::Precondition(error.to_string()),
        }
    }
}

impl<'a> Runtime<'a> {
    pub(crate) fn for_run(
        reporter: &'a dyn ModuleReporter,
        scratch: Option<&Path>,
    ) -> Result<Self, ContainerError> {
        let runtime = Self::discover(reporter)?;
        if let Some(dir) = scratch {
            runtime
                .session
                .journal(dir)
                .map_err(|error| ContainerError::RuntimeUnavailable {
                    runtime: runtime.name(),
                    detail: format!("cannot persist the container recovery label ({error})"),
                })?;
        }
        Ok(runtime)
    }

    pub(crate) fn discover(reporter: &'a dyn ModuleReporter) -> Result<Self, ContainerError> {
        let (found, rejections) = runtime_exec::discover(RUNTIMES);
        let Some(exec) = found else {
            let mut detail = String::new();
            for rejection in &rejections {
                detail.push_str(&format!(
                    "\n  {} was refused: {}",
                    rejection.path.display(),
                    rejection.reason
                ));
            }
            return Err(ContainerError::NoRuntime {
                candidates: RUNTIMES.join(", "),
                rejections: detail,
            });
        };

        let paths = if exec.path.file_name().is_some_and(|n| n == "podman") {
            podman::paths().map_err(ContainerError::PodmanStore)?
        } else {
            Vec::new()
        };
        Self::connect(exec, reporter, paths)
    }

    fn connect(
        exec: Interpreter,
        reporter: &'a dyn ModuleReporter,
        client_paths: podman::Paths,
    ) -> Result<Self, ContainerError> {
        let session = Session::create().map_err(|error| ContainerError::RuntimeUnavailable {
            runtime: exec.reported_path().to_owned(),
            detail: format!("could not create a private client configuration ({error})"),
        })?;
        let mut runtime = Self {
            exec,
            server_version: String::new(),
            client_paths,
            session: Arc::new(session),
            reporter,
        };
        // Require an actual daemon response. The CLI can print its own
        // version without talking to a server.
        let output = runtime.control(&["info", "--format", runtime.version_template()])?;
        runtime.server_version = disclosure::version(&output)
            .ok_or_else(|| ContainerError::RuntimeUnavailable {
                runtime: runtime.name(),
                detail: command_failure("engine version query", &output),
            })?
            .to_owned();
        Ok(runtime)
    }

    pub fn name(&self) -> String {
        self.exec.reported_path().to_owned()
    }

    fn podman(&self) -> bool {
        self.exec
            .path
            .file_name()
            .is_some_and(|name| name == "podman")
    }

    /// Docker documents LAN reachability of localhost publications before
    /// Engine 28. Check the server, even when the local CLI is newer.
    pub(crate) fn require_loopback(&self) -> Result<(), ContainerError> {
        if self.podman() || docker_loopback_supported(&self.server_version) {
            Ok(())
        } else {
            Err(ContainerError::UnsafeLoopback)
        }
    }

    fn version_template(&self) -> &'static str {
        if self.podman() {
            "{{.Version.Version}}"
        } else {
            "{{.ServerVersion}}"
        }
    }

    fn id_template(&self) -> &'static str {
        if self.podman() {
            "{{.ID}}"
        } else {
            "{{.Id}}"
        }
    }

    fn control(&self, args: &[&str]) -> Result<runtime_exec::Output, ContainerError> {
        self.control_with(args, CONTROL_TIMEOUT)
    }

    /// A control command with a caller-chosen deadline.
    ///
    /// A build takes minutes where a `ps` takes milliseconds, and one timeout
    /// for both would either kill builds or let a wedged `ps` hold the run.
    fn control_with(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<runtime_exec::Output, ContainerError> {
        self.invoke(args, None, timeout, Some(self.reporter), None)
    }

    fn invoke(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        timeout: Duration,
        reporter: Option<&dyn ModuleReporter>,
        image: Option<&Image>,
    ) -> Result<runtime_exec::Output, ContainerError> {
        // The only calls without a reporter are the bounded inspections and
        // removals needed to release resources, even during cancellation.
        if reporter.is_some() {
            self.admit_work()?;
        }
        // Ignore remote contexts even when the user's CLI has a saved default.
        // Discovery, workload and cleanup must use the same local endpoint.
        let local = match self.exec.path.file_name().and_then(|n| n.to_str()) {
            Some("docker") => "--host=unix:///var/run/docker.sock",
            Some("podman") => "--remote=false",
            _ => {
                return Err(ContainerError::RuntimeUnavailable {
                    runtime: self.name(),
                    detail: "no local endpoint policy for this runtime".into(),
                })
            }
        };
        let mut command = vec![local];
        command.extend_from_slice(args);
        let credentials = image
            .map(|image| self.session.credentials.environment(image))
            .unwrap_or_default();
        let mut output = runtime_exec::run_container(
            &self.exec,
            &command,
            input,
            timeout,
            reporter,
            ContainerClient {
                home: &self.session.home,
                credentials: &credentials,
                paths: &self.client_paths,
            },
        )
        .map_err(|source| ContainerError::Exec {
            runtime: self.name(),
            source,
        })?;
        // The engine can repeat a password even in control output.
        self.session.credentials.redact(&mut output.stdout);
        self.session.credentials.redact(&mut output.stderr);
        Ok(output)
    }

    pub(crate) fn id(&self) -> &str {
        &self.session.id
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.reporter.is_cancelled()
    }

    fn admit_work(&self) -> Result<(), ContainerError> {
        if let Some(message) = self.session.cleanup_failure.get() {
            return Err(ContainerError::Cleanup(message.clone()));
        }
        if self.is_cancelled() {
            return Err(ContainerError::Exec {
                runtime: self.name(),
                source: ExecError::Cancelled,
            });
        }
        Ok(())
    }

    // Some launch errors return before finish(). Record the failure where it
    // occurs, even when unwinding a partially created stack. Keep host paths
    // and runtime output out of the recovery instruction.
    fn cleanup_failed(&self, reason: &'static str) {
        let message = format!(
            "{reason}. Check local resources labelled {OWNER_KEY}={}.",
            self.id()
        );
        if self.session.cleanup_failure.set(message.clone()).is_ok() {
            self.reporter.request_stop(&message);
            self.reporter.warn(Warning {
                code: WarningCode::ValidationFailed,
                message,
                metric_key: None,
            });
        }
    }

    fn after_cleanup(&self, cause: ContainerError) -> ContainerError {
        match self.session.cleanup_failure.get() {
            Some(message) => ContainerError::Cleanup(format!("{cause}. {message}")),
            None => cause,
        }
    }

    pub(crate) fn finish(
        &self,
        outcome: Result<ModuleOutput, ModuleError>,
    ) -> Result<ModuleOutput, ModuleError> {
        if self.session.image_pending.load(Ordering::Acquire) {
            self.cleanup_failed("Image cleanup was not confirmed");
        }
        // Cleanup itself can request cancellation. Preserve both an earlier
        // workload error and the recovery label in the module result.
        if let Some(message) = self.session.cleanup_failure.get() {
            return Err(ModuleError::Workload(match outcome {
                Err(ModuleError::Workload(detail)) if detail.ends_with(message) => detail,
                Err(ModuleError::Cancelled) | Ok(_) => message.clone(),
                Err(error) => format!("{error}. {message}"),
            }));
        }
        match outcome {
            Ok(_) if self.is_cancelled() => Err(ModuleError::Cancelled),
            Ok(mut output) => {
                if let Some(limits) = self.session.checked_limits.get() {
                    output.context.insert(
                        "sandbox".into(),
                        serde_json::json!({
                            "engine": if self.podman() { "podman" } else { "docker" },
                            "version": self.server_version,
                            "limits": limits,
                        }),
                    );
                }
                Ok(output)
            }
            other => other,
        }
    }

    // Cleanup remains bounded but is never skipped because of cancellation.
    fn cleanup(&self, args: &[&str]) -> Option<runtime_exec::Output> {
        self.invoke(args, None, CONTROL_TIMEOUT, None, None).ok()
    }

    /// A foreground command can exit unsuccessfully after the engine has
    /// already removed its container. Confirm absence in the same local
    /// store, including stopped containers. A partial name match can only
    /// force the stricter ownership check. No list output authorises removal.
    fn already_removed(&self, name: &str) -> bool {
        self.cleanup(&[
            "ps",
            "--all",
            "--quiet",
            "--filter",
            &format!("name={name}"),
        ])
        .is_some_and(|out| {
            out.succeeded() && out.stdout.trim().is_empty() && out.stderr.trim().is_empty()
        })
    }

    fn remove(&self, args: &[&str], failure: &'static str) -> bool {
        let removed = self.cleanup(args).is_some_and(|out| out.succeeded());
        if !removed {
            self.cleanup_failed(failure);
        }
        removed
    }

    fn owned_id(&self, kind: &str, resource: &str) -> Option<String> {
        let labels = match kind {
            "container" => ".Config.Labels",
            "network" => ".Labels",
            _ => return None,
        };
        let format = format!(
            "{} {{{{index {labels} \"{OWNER_KEY}\"}}}}",
            self.id_template()
        );
        let output = self.cleanup(&[kind, "inspect", "--format", &format, resource])?;
        let (id, owner) = output.stdout.trim().split_once(' ')?;
        (output.succeeded() && valid_id(id) && owner == self.id()).then(|| id.to_owned())
    }

    // Failed starts can only be located by name. A successful launch also
    // has an immutable ID which must agree with the inspection.
    fn remove_container(&self, resource: &str, expected_id: Option<&str>) {
        let Some(id) = self
            .owned_id("container", resource)
            .filter(|id| expected_id.is_none_or(|expected| expected == id))
        else {
            self.cleanup_failed("Container ownership could not be verified during cleanup");
            return;
        };
        self.remove(&["rm", "-f", "-v", &id], "Container removal failed");
    }

    /// Builds an image from a context directory this agent created.
    ///
    /// **The only place a host path enters an argument vector in this module,
    /// and the exception is unavoidable**: a build context *is* a directory,
    /// and there is no way to hand a daemon one without naming it. The
    /// property `run_args` holds - that nothing from the host is ever visible
    /// inside a container - is untouched by this, because a build context is
    /// copied into the build rather than mounted into a running container, and
    /// because the directory named here is one this agent made under its own
    /// scratch path microseconds earlier.
    ///
    /// `context` is therefore never caller-supplied and never can be: the only
    /// caller is `deployment.container`, which passes a directory it created
    /// itself. It is checked to be absolute rather than trusted to be, because
    /// a relative path would resolve against the daemon's working directory
    /// rather than this process's and could land anywhere.
    ///
    pub fn build(
        &self,
        context: &Path,
        tag: &str,
        no_cache: bool,
        timeout: Duration,
    ) -> Result<runtime_exec::Output, ContainerError> {
        if !context.is_absolute() {
            return Err(ContainerError::Start {
                runtime: self.name(),
                detail: "the build context is not an absolute path".into(),
            });
        }
        let context = context.display().to_string();
        let label = format!("{OWNER_KEY}={}", self.id());
        let mut args: Vec<&str> = vec![
            "build",
            if self.podman() {
                "--pull=never"
            } else {
                "--pull=false"
            },
            "--label",
            &label,
            // No network during the build. A `RUN apt-get` in a generated
            // Dockerfile would turn a deployment measurement into a
            // measurement of a package mirror, and this module generates its
            // own Dockerfile so nothing needs one.
            "--network",
            "none",
            "-t",
            tag,
        ];
        if no_cache {
            args.push("--no-cache");
        }
        args.push(&context);
        self.image_operation(&args, timeout)
    }

    /// Writes an image to a tar archive at a path this agent created.
    pub fn save_image(
        &self,
        tag: &str,
        archive: &Path,
        timeout: Duration,
    ) -> Result<runtime_exec::Output, ContainerError> {
        let archive = archive.display().to_string();
        self.control_with(&["save", "-o", &archive, tag], timeout)
    }

    /// Reads an image back from a tar archive.
    pub fn load_image(
        &self,
        archive: &Path,
        timeout: Duration,
    ) -> Result<runtime_exec::Output, ContainerError> {
        let archive = archive.display().to_string();
        self.image_operation(&["load", "-i", &archive], timeout)
    }

    // A failed or interrupted build or load can still leave a tag.
    fn image_operation(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<runtime_exec::Output, ContainerError> {
        self.admit_work()?;
        self.session.image_pending.store(true, Ordering::Release);
        self.control_with(args, timeout)
    }

    /// Check the exact tag and owner before untagging. Never force-remove an
    /// image by ID, which could also remove tags used by other deployments.
    pub fn remove_image(&self, tag: &str) -> bool {
        if !self.session.image_pending.load(Ordering::Acquire) {
            return false;
        }
        if tag != format!("darcbench-deploy:{}", self.id()) {
            self.cleanup_failed("Image tag did not match the invocation during cleanup");
            return false;
        }
        let format = format!("{{{{index .Config.Labels \"{OWNER_KEY}\"}}}}");
        let inspected = self.cleanup(&["image", "inspect", "--format", &format, tag]);
        if inspected.is_some_and(|out| out.succeeded() && out.stdout.trim() == self.id()) {
            let removed = self.remove(&["rmi", tag], "Image removal failed");
            self.session
                .image_pending
                .store(!removed, Ordering::Release);
            return removed;
        }
        self.cleanup_failed("Image ownership could not be verified during cleanup");
        false
    }

    /// Require the pinned digest in local storage. A registry transfer handled
    /// by the daemon cannot be bounded or reliably cancelled by this process.
    /// The launch also forbids pulling if the image disappears after inspect.
    pub fn ensure_image_present(&self, image: &'static Image) -> Result<(), ContainerError> {
        let reference = image.reference()?;
        let found = self.control(&[
            "image",
            "inspect",
            "--format",
            self.id_template(),
            reference,
        ])?;
        if found.succeeded()
            && valid_id(
                found
                    .stdout
                    .trim()
                    .strip_prefix("sha256:")
                    .unwrap_or(found.stdout.trim()),
            )
        {
            return Ok(());
        }
        Err(ContainerError::Start {
            runtime: self.name(),
            detail: format!("preload {reference} on the local runtime before running this module. Automatic downloads are disabled"),
        })
    }

    /// Runs one command in a throwaway container and returns how long the
    /// whole round trip took.
    ///
    /// Create, start, exec, exit, remove — measured in the foreground, so the
    /// figure is a wall clock rather than the resolution of a poll. See
    /// [`ephemeral_run_args`] for the argument vector and why it is a second
    /// one.
    ///
    /// `None` if the command did not succeed. A container that failed to start
    /// also "finishes quickly", and timing that would report the fastest
    /// container start on record.
    pub fn run_ephemeral(
        &self,
        image: &'static Image,
        run_id: &str,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<Option<Duration>, ContainerError> {
        let started = Instant::now();
        let output =
            self.run_ephemeral_with(image, run_id, argv, &Ephemeral::default(), timeout)?;
        Ok(output.succeeded().then(|| started.elapsed()))
    }

    /// Runs one command in a throwaway container and returns what it printed.
    ///
    /// The general form. [`Self::run_ephemeral`] is the timing-only shape over
    /// it; this one is for a caller that wants the output, a network, another
    /// container's volumes, or to hand the command its input over a pipe.
    pub fn run_ephemeral_with(
        &self,
        image: &'static Image,
        run_id: &str,
        argv: &[&str],
        options: &Ephemeral<'_>,
        timeout: Duration,
    ) -> Result<runtime_exec::Output, ContainerError> {
        let reference = image.reference()?;
        Credentials::check_public(options.env)?;
        self.require_limits()?;
        let name = container_name(run_id, image.key);
        let args = ephemeral_run_args(image, self.id(), reference, &name, argv, options);
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();

        self.admit_work()?;
        let result = self.invoke(
            &borrowed,
            options.stdin,
            timeout,
            Some(self.reporter),
            Some(image),
        );
        if !result.as_ref().is_ok_and(|output| output.succeeded()) {
            // Both CLIs reserve 125–127 for launch problems. Keep the
            // ownership check on engine failures, signals and cancellation.
            if result
                .as_ref()
                .is_ok_and(|out| matches!(out.status, Some(1..=124)))
                && self.already_removed(&name)
            {
                return result;
            }
            self.remove_container(&name, None);
            if self.session.cleanup_failure.get().is_some() {
                return Err(self.after_cleanup(match result {
                    Err(error) => error,
                    Ok(output) => ContainerError::Start {
                        runtime: self.name(),
                        detail: command_failure("foreground command", &output),
                    },
                }));
            }
        }
        result
    }

    /// Creates a private network for one run and returns its name.
    ///
    /// # Why a network exists at all, when nothing else here needed one
    ///
    /// Every module before `wordpress.*` measured a single container. WordPress
    /// is the first workload that is genuinely two - a web server and a
    /// database that have to find each other - and Docker's default bridge does
    /// not give containers names to find each other *by*.
    ///
    /// The alternative was `--network container:<other>`, which makes the two
    /// share one network namespace and lets them talk over `127.0.0.1` with no
    /// new object to manage. It was rejected because it also makes them share
    /// one *published port surface*: the ports have to be declared on whichever
    /// container is created first, so the web server's port would be published
    /// by the database. That is the kind of arrangement that is clever on the
    /// day it is written and wrong the first time somebody changes it.
    ///
    /// # It is not `--internal`, and the reason is worth knowing
    ///
    /// The first version was. An internal network has no route off the machine,
    /// which is exactly what a benchmark stack should have - and it also has no
    /// port publishing, because Docker sets that up on the bridge an internal
    /// network deliberately lacks. `docker port` answered *"no public port
    /// '80/tcp' published"* and the web server was unreachable from the process
    /// that had to measure it.
    ///
    /// The application blocks external HTTP through WP_HTTP_BLOCK_EXTERNAL.
    /// This bridge has no egress firewall, as disclosed in the manifest.
    pub fn create_network(&self) -> Result<String, ContainerError> {
        self.admit_work()?;
        let name = format!("darcbench-{}", self.id());
        let label = format!("{OWNER_KEY}={}", self.id());
        let created = self.control(&["network", "create", "--label", &label, &name]);
        if !created.as_ref().is_ok_and(|out| out.succeeded()) {
            self.remove_network(&name);
            return Err(self.after_cleanup(match created {
                Err(error) => error,
                Ok(output) => ContainerError::Start {
                    runtime: self.name(),
                    detail: command_failure("private network creation", &output),
                },
            }));
        }
        Ok(name)
    }

    /// The runtime's own version and storage driver.
    ///
    /// **The storage driver is the fact that decides whether two
    /// `deployment.container` results may be compared at all.** overlay2 on
    /// ext4 and a driver that copies whole files on write differ by more than
    /// any two CPUs in this market do, so a build time from one says nothing
    /// about a machine running the other. It was declared in that module's
    /// `comparability` list from the day it was written and recorded nowhere,
    /// which made the declaration a promise the bundle could not keep.
    ///
    /// Both fall back to `unknown` rather than to a guess. An absent fact stops
    /// a comparison; a wrong one lets it proceed.
    pub fn identity(&self) -> (String, String) {
        let unchanged = self
            .control(&["info", "--format", self.version_template()])
            .is_ok_and(|out| disclosure::version(&out) == Some(&self.server_version));
        if !unchanged {
            return ("unknown".to_owned(), "unknown".to_owned());
        }
        let query = if self.podman() {
            "{{.Store.GraphDriverName}}"
        } else {
            "{{.Driver}}"
        };
        let driver = self
            .control(&["info", "--format", query])
            .ok()
            .and_then(|out| disclosure::driver(&out).map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned());
        (self.server_version.clone(), driver)
    }

    pub fn remove_network(&self, name: &str) {
        if name != format!("darcbench-{}", self.id()) {
            self.cleanup_failed("Network name did not match the invocation during cleanup");
            return;
        }
        let Some(id) = self.owned_id("network", name) else {
            self.cleanup_failed("Network ownership could not be verified during cleanup");
            return;
        };
        self.remove(&["network", "rm", &id], "Network removal failed");
    }
}

fn docker_loopback_supported(version: &str) -> bool {
    let version = version.strip_prefix('v').unwrap_or(version);
    let mut parts = version.splitn(2, ['+', '-']);
    let release = parts.next().unwrap_or_default();
    if parts.next().is_some_and(|suffix| {
        suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+~".contains(&b))
    }) {
        return false;
    }
    let mut components = release.split('.').map(|s| s.parse::<u32>());
    let (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) = (
        components.next(),
        components.next(),
        components.next(),
        components.next(),
    ) else {
        return false;
    };
    let core = (major, minor, patch);
    core > (28, 0, 0) || (core == (28, 0, 0) && !version[release.len()..].starts_with('-'))
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

// ---------------------------------------------------------------------------
// The argument vector
// ---------------------------------------------------------------------------

enum Mode {
    Detached,
    Foreground,
}

/// The control probe and both types of workload must ask for identical
/// resource limits and privileges. A foreground command removes itself.
fn common_args(image: &Image, owner: &str, name: &str, mode: Mode) -> Vec<String> {
    let (uid, gid) = image.run_as;
    vec![
        "run".into(),
        match mode {
            Mode::Detached => "--detach",
            Mode::Foreground => "--rm",
        }
        .into(),
        "--name".into(),
        name.into(),
        "--label".into(),
        format!("{OWNER_KEY}={owner}"),
        "--pull=never".into(),
        "--user".into(),
        format!("{uid}:{gid}"),
        "--memory".into(),
        memory_limit(),
        "--memory-swap".into(),
        memory_limit(),
        "--pids-limit".into(),
        TASK_LIMIT.to_string(),
        "--security-opt".into(),
        "no-new-privileges".into(),
        "--cap-drop".into(),
        "ALL".into(),
    ]
}

/// Builds the `run` arguments for a sandboxed service.
///
/// A pure function, separated from everything that touches a daemon, because
/// this vector *is* the isolation and it has to be provable on a machine with
/// no container runtime at all. Every dangerous thing a container can do is
/// something that would have to appear here, so a test that reads the whole
/// vector is a test of the whole boundary.
///
/// `env` is a slice of `KEY=VALUE` pairs the image needs to start, supplied by
/// the module. They reach the container's environment and nothing else - they
/// cannot become flags, because they follow `--env` one value at a time rather
/// than being spliced into a string.
///
/// # Why there is no root inside, and no `--rm`
///
/// Both of these were changed by the first run this module ever made against a
/// real daemon, and neither could have been found without one.
///
/// **The container runs as the image's own service account.** With
/// `--cap-drop ALL` and nothing else, the official PostgreSQL entrypoint dies
/// on its second line: it starts as root, `chown`s `PGDATA`, and `gosu`s down
/// to `postgres`. Dropping `CAP_CHOWN` stops the `chown` and `set -e` does the
/// rest — `chown: changing ownership of '/var/lib/postgresql/data': Operation
/// not permitted`.
///
/// The documented fix, and the one the image's own README gives, is to add
/// `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `SETUID` and `SETGID` back. That is the
/// wrong trade here. Those five are close to the whole interesting surface of
/// a container escape, and they would be granted for no purpose except letting
/// a process hold privileges long enough to drop them. Starting as `--user
/// 999:999` skips the entire dance: the entrypoint sees it is not root, does
/// not try to `chown`, and the privileges are never held rather than held and
/// surrendered. `no-new-privileges` then makes the state permanent.
///
/// The cost is that the tmpfs has to arrive already owned — Docker's default
/// is root-owned and `1777`, and PostgreSQL refuses a `PGDATA` that is group
/// or world accessible — so the mount carries `mode`, `uid` and `gid`. `0700`
/// rather than `0750`: the service account is the only account that has any
/// business in there.
///
/// Detached services stay inspectable through readiness checks. The
/// immutable ID identifies the service for exit checks and cleanup. Never
/// copy startup logs into a signed error, even when a probe fails.
fn run_args(
    podman: bool,
    image: &Image,
    owner: &str,
    reference: &str,
    name: &str,
    options: &Launch<'_>,
) -> Vec<String> {
    let (uid, gid) = image.run_as;
    let mut args = common_args(image, owner, name, Mode::Detached);
    // Published on loopback, never on a routable address. An unpublished port
    // would be safer still and is not possible for a service this process has
    // to reach - but WP-CLI is not one of those, and an entry with no service
    // port publishes nothing at all.
    if image.service_port != 0 {
        args.push("--publish".into());
        args.push(format!("127.0.0.1::{}", image.service_port));
    }

    // A private network when the run has one, so two containers can find each
    // other by name. Single-container databases need only their own loopback.
    if let Some(network) = options.network {
        args.push("--network".into());
        args.push(network.into());
        args.push("--network-alias".into());
        args.push(image.key.into());
    } else if image.service_port == 0 {
        args.push("--network".into());
        args.push("none".into());
    }

    // Namespaced kernel parameters. Present for exactly one image, where the
    // alternative was granting a capability - see the `wordpress` entry.
    for sysctl in image.sysctls {
        args.push("--sysctl".into());
        args.push((*sysctl).into());
    }

    if image.data_on_tmpfs {
        // The data directory is a tmpfs, so the service has somewhere to write
        // and nothing it writes touches a host filesystem or outlives the
        // container. This is also what makes every run start from an identical
        // empty database rather than whatever the last run left.
        //
        // Owned by the service account and `0700`, because the container is
        // not root and so cannot fix the ownership itself - and because the
        // default, root-owned and `1777`, is one PostgreSQL refuses outright.
        if podman {
            // Podman 4.9 rejects Docker's uid/gid options. U applies the
            // --user mapping to this new tmpfs only. There is no source
            // path, and no copy of any files from the image directory.
            args.push("--mount".into());
            args.push(format!(
                "type=tmpfs,destination={},tmpfs-size={},tmpfs-mode=0700,notmpcopyup,U=true",
                image.data_dir, TMPFS_SIZE_BYTES
            ));
        } else {
            args.push("--tmpfs".into());
            args.push(format!(
                "{}:rw,size={},mode=0700,uid={uid},gid={gid}",
                image.data_dir, TMPFS_SIZE_BYTES
            ));
        }
    }
    // The `else` is deliberately empty rather than mounting something. An
    // entry that is not on a tmpfs takes the image's own declared volume,
    // which Docker creates anonymously - so still nothing of the host is named
    // here, and `remove` takes the volume with the container.

    for pair in options.env {
        args.push("--env".into());
        args.push(pair.clone());
    }
    Credentials::append_names(&mut args, image);
    // The image reference is last. It came from `Image::reference`, which
    // only yields a `&'static str` for a digest-pinned entry - so an unpinned
    // image cannot reach this line at all. Nothing a caller typed can appear
    // here either.
    args.push(reference.into());
    // Everything past the reference is the container's command rather than a
    // flag to the runtime, which is what makes appending here safe.
    for part in options.command {
        args.push((*part).into());
    }
    args
}

/// What a caller may vary about a launch.
///
/// A struct rather than four more parameters, because three of the four are
/// `None` or empty for every module that existed before `wordpress.*` and a
/// call site full of `None, None, &[], &[]` says nothing about which is which.
#[derive(Clone, Copy, Debug, Default)]
pub struct Launch<'a> {
    /// `KEY=VALUE` pairs the image needs to start. They reach the container's
    /// environment and nothing else - they cannot become flags, because each
    /// follows its own `--env` rather than being spliced into a string.
    pub env: &'a [String],
    /// Overrides the image's own command. Fixed constants from a module.
    pub command: &'a [&'a str],
    /// A private network from [`Runtime::create_network`]. The container also
    /// gets an alias equal to the image key, which is how the other container
    /// addresses it.
    pub network: Option<&'a str>,
}

/// Builds the `run` arguments for a one-shot foreground command.
///
/// The second argument vector in this module, and it exists because
/// `deployment.container` asks a question the first one cannot answer: **what
/// does starting a container cost here?** [`run_args`] always detaches,
/// publishes a port and mounts a tmpfs, because it is building a service to
/// measure. Timing that would measure the service. What is wanted instead is
/// the smallest possible round trip — create, start, exec something trivial,
/// exit, remove — timed in the foreground so the number is a wall clock and not
/// the resolution of a polling loop.
///
/// It is a separate function rather than a flag on the first because the two
/// vectors have to be *read* separately. This vector is the isolation for every
/// container that goes through it, so the same tests apply to the whole of it:
/// no host path, no added capability, nothing privileged, nothing published.
///
/// **Nothing is published and nothing is mounted**, which makes this strictly
/// more contained than [`run_args`] rather than a relaxation of it. `--rm` *is*
/// used here, and for once it is right: the container is expected to exit, its
/// exit is the measurement, and there is no startup log to lose because the
/// command is chosen to do nothing at all.
///
/// `argv` is a fixed vector of constants the module owns. Nothing a caller
/// typed reaches it, for the same reason nothing does in [`Sandbox::exec`].
fn ephemeral_run_args(
    image: &Image,
    owner: &str,
    reference: &str,
    name: &str,
    argv: &[&str],
    options: &Ephemeral<'_>,
) -> Vec<String> {
    let mut args = common_args(image, owner, name, Mode::Foreground);
    // Only when there is something to send. Without it the runtime gives the
    // container a closed standard input, and a command waiting to read from it
    // gets EOF immediately - which is not an error, just silence, and cost one
    // debugging cycle to see: `wp eval-file -` produced no output at all
    // rather than complaining.
    //
    // `-i` and not `-t`: a pseudo-terminal would make the runtime line-buffer
    // and echo, and this is a pipe between two programs rather than a session
    // for a person.
    if options.stdin.is_some() {
        args.push("--interactive".into());
    }

    match options.network {
        // Not merely unpublished: no network namespace with an interface at
        // all. Nothing here has anything to talk to.
        None => {
            args.push("--network".into());
            args.push("none".into());
        }
        Some(network) => {
            args.push("--network".into());
            args.push(network.into());
        }
    }

    // The *only* way a filesystem is shared between two containers here, and
    // it names a container rather than a host path - which is what keeps
    // `no_host_path_can_reach_the_argument_vector` true. WP-CLI has to see the
    // same WordPress that Apache is serving; a tmpfs is visible to one
    // container and a bind mount is forbidden, so this is what is left.
    if let Some(container) = options.volumes_from {
        args.push("--volumes-from".into());
        args.push(container.into());
    }

    for pair in options.env {
        args.push("--env".into());
        args.push(pair.clone());
    }
    Credentials::append_names(&mut args, image);

    args.push(reference.into());
    for argument in argv {
        args.push((*argument).into());
    }
    args
}

/// What a caller may vary about a one-shot container.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ephemeral<'a> {
    pub env: &'a [String],
    /// A private network, or `None` for no network interface at all.
    pub network: Option<&'a str>,
    /// A container whose volumes this one should see.
    pub volumes_from: Option<&'a str>,
    /// Written to the command's standard input.
    ///
    /// How a 1.6 MB fixture reaches a container without a host path appearing
    /// in an argument vector. See `runtime_exec::run_with_stdin`.
    pub stdin: Option<&'a [u8]>,
}

// ---------------------------------------------------------------------------
// The sandbox
// ---------------------------------------------------------------------------

/// A running, isolated service. Drop verifies ownership and attempts removal.
pub struct Sandbox<'a> {
    runtime: Runtime<'a>,
    service_start: Option<(Instant, darcbench_inventory::ContainerCounters)>,
    id: String,
    address: Option<SocketAddr>,
    ready_probe: &'static [&'static str],
}

impl<'a> Sandbox<'a> {
    pub fn launch(
        runtime: &Runtime<'a>,
        image: &'static Image,
        run_id: &str,
        env: &[String],
    ) -> Result<Self, ContainerError> {
        Self::launch_with(
            runtime,
            image,
            run_id,
            &Launch {
                env,
                ..Launch::default()
            },
        )
    }

    /// [`Self::launch`], with everything a caller may vary.
    pub fn launch_with(
        runtime: &Runtime<'a>,
        image: &'static Image,
        run_id: &str,
        options: &Launch<'_>,
    ) -> Result<Self, ContainerError> {
        let mut sandbox = Self::launch_without_waiting(runtime, image, run_id, options)?;
        let ready = sandbox.checked_cgroup().and_then(|scope| {
            sandbox.service_start = Some((Instant::now(), scope.counters));
            sandbox.wait_ready()
        });
        if let Err(error) = ready {
            drop(sandbox);
            return Err(runtime.after_cleanup(error));
        }
        Ok(sandbox)
    }

    /// Starts `image` and returns as soon as its port is published, without
    /// waiting for the service inside to be serving.
    ///
    /// For a caller that wants to *measure* how long becoming ready takes.
    /// [`Self::wait_ready`] polls on a one-second cadence, which is the right
    /// cost for a guard and useless as a stopwatch for an event that takes a
    /// few hundred milliseconds — so `deployment.container` times its own
    /// tight loop instead of being handed a number rounded to the second.
    ///
    /// [`Drop`] still attempts removal if the caller's loop gives up. The
    /// caller checks readiness itself so the response time can be measured.
    ///
    /// `options.command` overrides the image's own, for an image whose default
    /// does not serve. Fixed constants from the module, never anything a caller
    /// typed — the same rule as everywhere else here.
    pub fn launch_without_waiting(
        runtime: &Runtime<'a>,
        image: &'static Image,
        run_id: &str,
        options: &Launch<'_>,
    ) -> Result<Self, ContainerError> {
        // Before anything else, so an unpinned image never reaches a daemon.
        let reference = image.reference()?;
        Credentials::check_public(options.env)?;
        if image.service_port != 0 {
            runtime.require_loopback()?;
        }
        runtime.require_limits()?;
        let name = container_name(run_id, image.key);
        let args = run_args(
            runtime.podman(),
            image,
            runtime.id(),
            reference,
            &name,
            options,
        );
        let mut sandbox = Self::start_detached(runtime, &name, &args, Some(image))?;
        if image.service_port != 0 {
            match published_port(runtime, &sandbox.id, image.service_port) {
                Ok(address) => sandbox.address = Some(address),
                Err(error) => {
                    drop(sandbox);
                    return Err(runtime.after_cleanup(error));
                }
            }
        }
        Ok(sandbox)
    }

    fn start_detached(
        runtime: &Runtime<'a>,
        name: &str,
        args: &[String],
        credentials: Option<&'static Image>,
    ) -> Result<Self, ContainerError> {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();

        runtime.admit_work()?;
        let started = runtime.invoke(
            &borrowed,
            None,
            CONTROL_TIMEOUT,
            Some(runtime.reporter),
            credentials,
        );
        if !started
            .as_ref()
            .is_ok_and(|out| out.succeeded() && valid_id(out.stdout.trim()))
        {
            runtime.remove_container(name, None);
            return Err(runtime.after_cleanup(match started {
                Err(error) => error,
                Ok(output) => ContainerError::Start {
                    runtime: runtime.name(),
                    detail: command_failure("detached launch", &output),
                },
            }));
        }

        // Use the immutable ID for exec, shared volumes and cleanup. A name
        // can be reused after a daemon restart or an external removal.
        Ok(Self {
            runtime: runtime.clone(),
            service_start: None,
            id: started?.stdout.trim().to_owned(),
            address: None,
            ready_probe: credentials.map_or(&[][..], |image| image.ready_probe),
        })
    }

    pub fn address(&self) -> Option<SocketAddr> {
        self.address
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Runs a command *inside* the container and returns what it printed.
    ///
    /// This is how `database.oltp` reaches `pgbench`: the tool ships in the
    /// image, so the measurement is taken by a client the image's publisher
    /// built, against a server in the same container. No database driver has
    /// to exist in this workspace, and nothing on the host is involved.
    ///
    /// `argv` is a fixed vector a module builds from constants and numbers.
    /// It is passed through element by element - never joined into a string
    /// and never handed to a shell - so a value containing a space or a
    /// semicolon is one argument and stays one argument.
    pub fn exec(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<runtime_exec::Output, ContainerError> {
        let mut args: Vec<&str> = vec!["exec", &self.id];
        args.extend_from_slice(argv);
        self.runtime.control_with(&args, timeout)
    }

    /// Polls until the service is serving, the container dies, or the deadline
    /// passes.
    ///
    /// # Why the readiness signal comes from inside the container
    ///
    /// This used to be a TCP connect from the host to the published port, on
    /// the reasoning that it is the one signal every service has in common and
    /// that speaking a protocol to find out whether that protocol is up would
    /// put a client for each service into the isolation tier.
    ///
    /// The reasoning was sound and the check was worthless, which the first
    /// real launch showed within a second. Docker publishes a port by putting
    /// a userland proxy on it, and that proxy starts listening when the
    /// *container* starts — not when the service inside it does. So the connect
    /// succeeded immediately, every time, whatever the service was doing.
    /// Measured on this host: at 0.5 s the host port accepted connections and
    /// `pg_isready` still said no. `database.oltp` then failed in 0.8 s with
    /// `connection refused` from `pgbench`, having been handed a sandbox
    /// declared ready.
    ///
    /// `database.cache` passed the same broken check, which is the part worth
    /// keeping in mind: Valkey starts in about a tenth of a second, so it won
    /// the race every time. A green result from an unsound check is not
    /// evidence, and the two modules differed only in how fast their service
    /// happened to start.
    ///
    /// So the probe runs inside the container, and each image brings its own —
    /// `pg_isready`, `redis-cli ping` — which is not a client in this tier but
    /// a command in an image the tier already trusts enough to run. The host
    /// connect stays as a first gate, because it does prove one thing the
    /// in-container probe cannot: that the port was published where this
    /// process can reach it, which is where the load will come from.
    ///
    /// # And why liveness is checked too
    ///
    /// A terminal state and exit code can identify a failed startup
    /// sooner than the readiness deadline. A second inspection may confirm
    /// an out-of-memory kill. Neither a signal number nor private service
    /// output is used to infer a cause.
    ///
    /// Check the daemon at the coarser [`LIVENESS_POLL`] cadence to keep
    /// probe traffic out of the workload. All checks share one deadline.
    fn wait_ready(&self) -> Result<(), ContainerError> {
        self.wait_ready_for(READY_TIMEOUT)
    }

    fn wait_ready_for(&self, budget: Duration) -> Result<(), ContainerError> {
        let started = Instant::now();
        let remaining = |limit: Duration| {
            let time = limit.min(budget.saturating_sub(started.elapsed()));
            (!time.is_zero()).then_some(time)
        };
        let mut port_reachable = self.address.is_none();
        loop {
            self.runtime.admit_work()?;
            if let Some(address) = self.address.filter(|_| !port_reachable) {
                let Some(timeout) = remaining(READY_POLL) else {
                    break;
                };
                port_reachable = TcpStream::connect_timeout(&address, timeout).is_ok();
            }
            if port_reachable {
                let Some(timeout) = remaining(PROBE_TIMEOUT) else {
                    break;
                };
                let ready = self
                    .exec(self.ready_probe, timeout)
                    .is_ok_and(|o| o.succeeded());
                self.runtime.admit_work()?;
                // A CLI can return success just after its time has run out.
                if ready && started.elapsed() < budget {
                    return Ok(());
                }
            }
            let Some(timeout) = remaining(PROBE_TIMEOUT) else {
                break;
            };
            if let Some(mut status) = self.exited_status(timeout) {
                if let Some(time) = remaining(PROBE_TIMEOUT) {
                    if self.oom_killed(time) {
                        status.push_str(", engine reported an out-of-memory kill");
                    }
                }
                self.runtime.admit_work()?;
                return Err(ContainerError::Exited {
                    status,
                    waited: started.elapsed(),
                    log: String::new(),
                });
            }
            self.runtime.admit_work()?;
            let Some(pause) = remaining(LIVENESS_POLL) else {
                break;
            };
            let until = Instant::now() + pause;
            loop {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(50)));
                self.runtime.admit_work()?;
            }
        }
        self.runtime.admit_work()?;
        Err(ContainerError::NotReady {
            waited: budget,
            log: String::new(),
        })
    }

    /// Missing, malformed or unsuccessful inspections cannot establish
    /// either readiness or a service exit.
    fn exited_status(&self, timeout: Duration) -> Option<String> {
        let output = self
            .runtime
            .control_with(
                &[
                    "inspect",
                    "--format",
                    "{{.State.Status}} {{.State.ExitCode}}",
                    &self.id,
                ],
                timeout,
            )
            .ok()?;
        terminal_status(&output)
    }

    /// This optional field can be unavailable on older engines. Request
    /// it only on failure so an unsupported format cannot hide an exit.
    fn oom_killed(&self, timeout: Duration) -> bool {
        self.runtime
            .control_with(
                &["inspect", "--format", "{{.State.OOMKilled}}", &self.id],
                timeout,
            )
            .is_ok_and(|output| {
                output.stderr.is_empty() && disclosure::line(&output) == Some("true")
            })
    }
}

impl Drop for Sandbox<'_> {
    fn drop(&mut self) {
        // Include anonymous volumes, in particular WordPress's document root.
        self.runtime.remove_container(&self.id, Some(&self.id));
    }
}

fn container_name(run_id: &str, key: &str) -> String {
    format!("darcbench-{}-{key}", safe_suffix(run_id))
}

/// The filtered form of a run id, for anything that becomes a runtime object's
/// name.
///
/// Filtered rather than trusted for the reason above: "it cannot contain that"
/// is a property of a type two crates away, and this is the string that becomes
/// an argument.
fn safe_suffix(run_id: &str) -> String {
    run_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(48)
        .collect()
}

/// Asks the runtime which loopback port the service was published on.
fn published_port(
    runtime: &Runtime<'_>,
    name: &str,
    service_port: u16,
) -> Result<SocketAddr, ContainerError> {
    let spec = format!("{service_port}/tcp");
    let output = runtime.control(&["port", name, &spec])?;
    // `docker port` prints `127.0.0.1:49154`, one line per binding. Only a
    // loopback binding is accepted: if a runtime ever published elsewhere
    // despite the `--publish` above, connecting to it anyway would make the
    // one guarantee this module offers silently false.
    if output.succeeded() {
        if let Some(address) = parse_published_port(&output.stdout) {
            return Ok(address);
        }
    }
    Err(ContainerError::NoPort { port: service_port })
}

/// Accept only the single binding requested. A second binding, even when
/// one line is correct, may expose the service beyond the local machine.
fn parse_published_port(text: &str) -> Option<SocketAddr> {
    let address: SocketAddr = text.trim().parse().ok()?;
    (address.port() != 0 && address == loopback(address.port())).then_some(address)
}

// Both live events and the signed bundle can carry these messages. Publish
// operation names and exit codes only. Even short CLI output can include
// registry details, host paths, credentials or a service log.
fn command_failure(operation: &'static str, output: &runtime_exec::Output) -> String {
    match output.status {
        Some(0) => format!("{operation} returned an invalid response"),
        Some(code) => format!("{operation} failed with exit code {code}"),
        None => format!("{operation} terminated without an exit code"),
    }
}

fn terminal_status(output: &runtime_exec::Output) -> Option<String> {
    let (state, code) = disclosure::line(output)?.split_once(' ')?;
    if !matches!(state, "exited" | "dead" | "stopped") {
        return None;
    }
    let status = code.parse::<u8>().ok()?;
    (code == status.to_string()).then(|| format!("{state} ({status})"))
}

/// The loopback address a sandbox is reachable on, for a module's own use.
pub fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Stands in for a real allow-list entry, so the argument vector can be
    /// tested on a machine with no container runtime. It is `pub(self)` and
    /// lives in the test module, so it cannot reach [`Image::from_allow_list`]
    /// and cannot be launched by anything.
    const TEST_REFERENCE: &str =
        "example@sha256:0000000000000000000000000000000000000000000000000000000000000000";

    const TEST_IMAGE: Image = Image {
        key: "testsvc",
        pin: Pin::Pinned(TEST_REFERENCE),
        service_port: 3306,
        data_dir: "/var/lib/testsvc",
        run_as: (999, 998),
        ready_probe: &["testsvc-isready"],
        download_bytes: 1_000_000,
        data_on_tmpfs: true,
        sysctls: &[],
        justification: "test fixture; never launched",
    };

    fn args() -> Vec<String> {
        let env = ["PASSWORD=x".to_string()];
        run_args(
            false,
            &TEST_IMAGE,
            "test-owner",
            TEST_REFERENCE,
            "darcbench-run_abc-testsvc",
            &Launch {
                env: &env,
                ..Launch::default()
            },
        )
    }

    #[test]
    fn no_host_path_can_reach_the_argument_vector() {
        // The failure this prevents is total: `-v /:/host` on a container
        // running as root is a root shell on the machine being benchmarked.
        // Asserted over the whole vector rather than over the code that builds
        // it, so a mount added anywhere still fails this.
        let args = args();
        for forbidden in ["-v", "--volume", "--mount", "--privileged", "--device"] {
            assert!(
                !args.iter().any(|arg| arg == forbidden),
                "`{forbidden}` reached the argument vector: {args:?}"
            );
        }
        // And nothing that looks like a bind mount, whatever flag carried it.
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains(":/") && arg.contains('/') && arg.starts_with('/')),
            "an argument looks like a host bind mount: {args:?}"
        );
    }

    #[test]
    fn a_published_port_is_never_reachable_off_this_machine() {
        // A benchmark database reachable from the network is a benchmark
        // database somebody else can reach.
        let args = args();
        let publish = args
            .iter()
            .position(|arg| arg == "--publish")
            .expect("nothing was published");
        let spec = &args[publish + 1];
        assert!(spec.starts_with("127.0.0.1:"), "published as {spec}");
        assert!(!spec.starts_with("0.0.0.0"), "published as {spec}");
    }

    #[test]
    fn the_data_directory_is_a_tmpfs_that_cannot_outlive_the_run() {
        // Two properties in one: no host disk is written, and every run starts
        // from an identical empty database rather than whatever the last one
        // left behind.
        let args = args();
        let tmpfs = args
            .iter()
            .position(|arg| arg == "--tmpfs")
            .expect("no tmpfs");
        assert!(args[tmpfs + 1].starts_with("/var/lib/testsvc:rw,size="));
    }

    #[test]
    fn nothing_inside_the_container_is_ever_root() {
        // The alternative fix for the startup failure this replaced was
        // `--cap-add CHOWN,DAC_OVERRIDE,FOWNER,SETUID,SETGID`, which is what
        // the image's own documentation suggests. This test is the reason that
        // cannot quietly come back: it fails on a `--user` that is missing, on
        // one that is `0`, and on any capability being added at all.
        let args = args();
        let user = args
            .iter()
            .position(|arg| arg == "--user")
            .expect("the container was not given a user, so it runs as root");
        let spec = &args[user + 1];
        assert_eq!(spec, "999:998", "ran as {spec}");
        let (uid, gid) = spec.split_once(':').expect("not a uid:gid pair");
        assert_ne!(uid, "0", "the container runs as root");
        assert_ne!(gid, "0", "the container runs as the root group");
        assert!(
            !args.iter().any(|arg| arg == "--cap-add"),
            "a capability was added back: {args:?}"
        );
    }

    #[test]
    fn the_tmpfs_arrives_owned_by_the_service_account_and_closed_to_everyone_else() {
        // A container that is not root cannot fix the ownership of its own
        // data directory, so the mount has to arrive correct. Docker's default
        // is root-owned and 1777, which PostgreSQL refuses outright and which
        // would be worth refusing anyway.
        let args = args();
        let tmpfs = args
            .iter()
            .position(|arg| arg == "--tmpfs")
            .expect("no tmpfs");
        let spec = &args[tmpfs + 1];
        assert!(spec.contains("uid=999"), "{spec}");
        assert!(spec.contains("gid=998"), "{spec}");
        assert!(spec.contains("mode=0700"), "{spec}");
    }

    #[test]
    fn a_container_that_dies_at_startup_remains_inspectable() {
        let args = args();
        assert!(!args.iter().any(|arg| arg == "--rm"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--label" && w[1] == format!("{OWNER_KEY}=test-owner")),
            "every service must carry its run label"
        );
    }

    #[test]
    fn every_allowed_image_brings_a_readiness_probe_of_its_own() {
        // The check this replaced was a TCP connect from the host, which
        // Docker's userland proxy answers as soon as the container exists and
        // regardless of what the service inside is doing. It passed instantly
        // and always, and it handed `database.oltp` a PostgreSQL that was
        // still running `initdb`.
        //
        // A probe is therefore per-image and mandatory. An entry added without
        // one fails here rather than silently inheriting the old behaviour,
        // which is the failure mode that made the original worth fixing.
        for image in ALLOWED_IMAGES {
            assert!(
                !image.ready_probe.is_empty(),
                "{} has no readiness probe, so it would be declared ready as soon as its \
                 container existed",
                image.key
            );
            for argument in image.ready_probe {
                assert!(
                    !argument.is_empty(),
                    "{}: an empty argument in the probe",
                    image.key
                );
            }
        }
    }

    #[test]
    fn every_allowed_image_runs_as_a_service_account() {
        // Applied to the real table rather than the fixture, because the way
        // this goes wrong is a new entry added without the field being thought
        // about.
        for image in ALLOWED_IMAGES {
            let (uid, gid) = image.run_as;
            assert_ne!(uid, 0, "{} would run as root", image.key);
            assert_ne!(gid, 0, "{} would run as the root group", image.key);
        }
    }

    #[test]
    fn the_ephemeral_vector_is_at_least_as_contained_as_the_service_one() {
        // A second argument vector is a second chance to get the isolation
        // wrong, so it gets the same treatment as the first: the whole vector
        // is read, not the code that builds it.
        //
        // Asserted as "at least as contained", not "the same": this one is
        // strictly tighter. Nothing is published, nothing is mounted and the
        // network namespace has no interface at all, because a container whose
        // whole job is to exit has nothing to talk to and nowhere to write.
        let args = ephemeral_run_args(
            &TEST_IMAGE,
            "test-owner",
            TEST_REFERENCE,
            "n",
            &["true"],
            &Ephemeral::default(),
        );

        for forbidden in [
            "-v",
            "--volume",
            "--mount",
            "--privileged",
            "--device",
            "--cap-add",
            "--publish",
            "-p",
            "--tmpfs",
        ] {
            assert!(
                !args.iter().any(|arg| arg == forbidden),
                "`{forbidden}` reached the ephemeral vector: {args:?}"
            );
        }
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--cap-drop" && w[1] == "ALL"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--security-opt" && w[1] == "no-new-privileges"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--network" && w[1] == "none"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--user" && w[1] == "999:998"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--label" && w[1] == format!("{OWNER_KEY}=test-owner")));
        // `--rm` is right here and wrong in `run_args`, which is worth an
        // assertion rather than a comment: this container is *expected* to
        // exit, its exit is the measurement, and there is no startup log to
        // lose because the command does nothing.
        assert!(args.iter().any(|arg| arg == "--rm"));
        assert!(!args.iter().any(|arg| arg == "--detach"));
    }

    #[test]
    fn a_command_given_input_is_given_a_standard_input_to_read_it_from() {
        // The runtime closes stdin unless asked not to, so a command that
        // reads gets EOF and does nothing - silently. `wp eval-file -` did
        // exactly that: no output, no error, no import.
        let payload = b"<?php".to_vec();
        let with = ephemeral_run_args(
            &TEST_IMAGE,
            "test-owner",
            TEST_REFERENCE,
            "n",
            &["true"],
            &Ephemeral {
                stdin: Some(&payload),
                ..Ephemeral::default()
            },
        );
        assert!(with.iter().any(|arg| arg == "--interactive"));
        // And never a TTY: this is a pipe between two programs, and a
        // pseudo-terminal would line-buffer and echo it.
        assert!(!with.iter().any(|arg| arg == "--tty" || arg == "-t"));

        // Absent when there is nothing to send, so the default stays "a child
        // that reads from stdin exits rather than blocking".
        let without = ephemeral_run_args(
            &TEST_IMAGE,
            "test-owner",
            TEST_REFERENCE,
            "n",
            &["true"],
            &Ephemeral::default(),
        );
        assert!(!without.iter().any(|arg| arg == "--interactive"));
    }

    #[test]
    fn the_ephemeral_command_cannot_be_read_as_a_flag() {
        // Everything after the image reference is the container's command
        // rather than an argument to the runtime, so the reference has to come
        // before all of it. If a command element could land ahead of the
        // reference it would be parsed by the runtime instead of passed to the
        // container - which is the whole of the difference between running
        // `true` and running `--privileged`.
        let hostile = ["--privileged", "-v", "/:/host"];
        let args = ephemeral_run_args(
            &TEST_IMAGE,
            "test-owner",
            TEST_REFERENCE,
            "n",
            &hostile,
            &Ephemeral::default(),
        );
        let reference_at = args
            .iter()
            .position(|arg| arg == TEST_REFERENCE)
            .expect("the image reference is missing");
        assert_eq!(
            &args[reference_at + 1..],
            &hostile,
            "the command must be exactly the tail after the reference"
        );
        for argument in &hostile {
            assert!(
                args[..reference_at].iter().all(|arg| arg != argument),
                "`{argument}` appeared before the image reference: {args:?}"
            );
        }
    }

    #[test]
    fn the_container_drops_every_capability_and_gains_no_privileges() {
        let args = args();
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--cap-drop" && w[1] == "ALL"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--security-opt" && w[1] == "no-new-privileges"));
    }

    #[test]
    fn a_runaway_container_cannot_take_the_host_down() {
        let args = args();
        let limit = memory_limit();
        assert!(args.windows(2).any(|w| w[0] == "--memory" && w[1] == limit));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--memory-swap" && w[1] == limit));
        assert!(args.windows(2).any(|w| w[0] == "--pids-limit"));
    }

    #[test]
    fn the_memory_limit_covers_the_data_directory_it_has_to_hold() {
        // A tmpfs is page cache, and its pages are charged to the cgroup that
        // faults them in. So a limit equal to the tmpfs size leaves the service
        // nothing: `database.oltp` built a 324 MiB dataset under a 512 MiB
        // limit with a 512 MiB tmpfs and was OOM-killed mid-phase.
        //
        // The point of this test is not the arithmetic, which is trivial. It
        // is that the two constants are one budget, and that someone raising
        // the tmpfs to hold a bigger dataset has to raise the ceiling with it.
        assert!(
            sandbox_memory_budget_bytes() > TMPFS_SIZE_BYTES,
            "the memory ceiling does not exceed the tmpfs it must contain, so a full data \
             directory leaves the service no memory at all"
        );
        assert_eq!(
            sandbox_memory_budget_bytes(),
            TMPFS_SIZE_BYTES + SERVICE_MEMORY_BYTES
        );
        // And the flag says bytes explicitly, so no unit suffix can be misread.
        assert!(memory_limit().ends_with('b'), "{}", memory_limit());
    }

    #[test]
    fn environment_values_cannot_become_flags() {
        // Each pair follows its own `--env`, so a value containing a space or
        // a leading dash is one argument and stays one argument.
        let hostile = vec![
            "PASSWORD=--privileged".to_string(),
            "X=a b --volume /:/host".to_string(),
        ];
        let args = run_args(
            false,
            &TEST_IMAGE,
            "test-owner",
            TEST_REFERENCE,
            "n",
            &Launch {
                env: &hostile,
                ..Launch::default()
            },
        );
        for pair in &hostile {
            let at = args.iter().position(|arg| arg == pair).unwrap();
            assert_eq!(args[at - 1], "--env", "{pair} was not preceded by --env");
        }
        assert!(!args.iter().any(|arg| arg == "--privileged"));
    }

    #[test]
    fn the_image_reference_is_the_last_argument_and_comes_from_the_allow_list() {
        let args = args();
        assert_eq!(args.last().unwrap(), TEST_REFERENCE);
    }

    #[test]
    fn an_unpinned_image_cannot_reach_a_daemon() {
        // The whole of the pending-entry design. `reference()` is the only
        // source of the string that becomes the last argument, and it refuses
        // for a `Pending` entry - so there is no path from an unpinned image
        // to a running container, and the refusal carries the tag whoever
        // pins it should resolve.
        const UNPINNED: Image = Image {
            key: "notyet",
            pin: Pin::Pending {
                resolve_from: "postgres:17-bookworm",
                blocked_by: "no registry access on the machine this was written on",
            },
            service_port: 5432,
            data_dir: "/var/lib/x",
            run_as: (999, 999),
            ready_probe: &["pg_isready"],
            download_bytes: 1_000_000,
            data_on_tmpfs: true,
            sysctls: &[],
            justification: "a fixture long enough to satisfy the justification check above",
        };
        assert!(!UNPINNED.is_pinned());
        let error = UNPINNED.reference().unwrap_err();
        assert!(matches!(error, ContainerError::ImageNotPinned { .. }));
        let message = error.to_string();
        assert!(message.contains("not measured"), "{message}");
        assert!(message.contains("postgres:17-bookworm"), "{message}");
        assert!(message.contains("no registry access"), "{message}");
    }

    #[test]
    fn a_pending_entry_names_a_tag_to_resolve_and_a_reason() {
        // A pending entry with no tag leaves whoever pins it guessing which
        // version the module was written against, and one with no reason is a
        // `TODO` with better formatting.
        for image in ALLOWED_IMAGES {
            if let Pin::Pending {
                resolve_from,
                blocked_by,
            } = image.pin
            {
                assert!(
                    resolve_from.contains(':'),
                    "{}: `{resolve_from}` is not a tagged reference",
                    image.key
                );
                assert!(
                    blocked_by.len() > 20,
                    "{}: the reason is too short to be one",
                    image.key
                );
            }
        }
    }

    #[test]
    fn every_allowed_image_is_pinned_by_digest() {
        // A tag is a mutable pointer. A tag-pinned benchmark measures whatever
        // the publisher pushed last, so two runs a month apart are not
        // comparable even though nothing in DARCBench changed - and a
        // compromised tag is a compromised benchmark (T-SUPPLY).
        //
        // This is what stopped the first entry from being `postgres:17`, and
        // it is what will stop the next one.
        for image in ALLOWED_IMAGES {
            if let Pin::Pinned(reference) = image.pin {
                assert!(
                    reference.contains("@sha256:"),
                    "{} is not pinned by digest: {reference}",
                    image.key
                );
                // No tag alongside the digest either: `repo:tag@sha256:...`
                // parses, and reads as though the tag meant something.
                assert!(
                    !reference
                        .split('@')
                        .next()
                        .unwrap_or_default()
                        .contains(':'),
                    "{} carries a tag as well as a digest: {reference}",
                    image.key
                );
            }
            assert!(
                image.justification.len() > 40 && !image.justification.contains("  "),
                "{} has no real justification",
                image.key
            );
            assert!(image.data_dir.starts_with('/'), "{}", image.key);
        }
    }

    #[test]
    fn an_image_cannot_be_named_into_existence() {
        // There is no public constructor, so the only way to a launchable
        // image is the allow-list. A caller cannot assemble one from a string,
        // which is what keeps configuration, an HTTP request or a command line
        // from reaching "run this image".
        // `mysql` rather than `mariadb`, which this test used until MariaDB
        // joined the list for `wordpress.*`. The example has to be a service
        // somebody would plausibly reach for and that is deliberately absent -
        // and MySQL is exactly that: `database.oltp` explains why the
        // MySQL family is not measured, and nothing may route around it by
        // naming the image.
        assert!(Image::from_allow_list("mysql").is_none());
        assert!(Image::from_allow_list("postgres").is_some());
        assert!(Image::from_allow_list("../../etc").is_none());
        assert!(Image::from_allow_list("").is_none());
    }

    #[test]
    fn only_containers_this_agent_labelled_can_be_removed() {
        let args = args();
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--label" && pair[1] == format!("{OWNER_KEY}=test-owner")));
        assert!(args.iter().any(|arg| arg == "--pull=never"));
    }

    #[test]
    fn a_container_name_cannot_carry_anything_a_flag_parser_would_notice() {
        let name = container_name("run_../../etc/passwd; rm -rf /", "svc");
        assert_eq!(name, "darcbench-run_etcpasswdrm-rf-svc");
        assert!(!name.contains('/'));
        assert!(!name.contains(' '));
        assert!(name.starts_with("darcbench-"));

        // And a run id long enough to be an attack on the name itself.
        let long = container_name(&"a".repeat(500), "svc");
        assert!(long.len() < 80, "{}", long.len());
    }

    #[test]
    fn a_published_port_that_is_not_loopback_is_refused() {
        assert_eq!(
            parse_published_port("127.0.0.1:49154\n"),
            Some(loopback(49154))
        );
        for bad in [
            "0.0.0.0:49154",
            "[::]:49154",
            "[::1]:49154",
            "127.0.0.1:0",
            "127.0.0.1:49154\n0.0.0.0:49154",
            "127.0.0.1:49154\nbad",
        ] {
            assert_eq!(parse_published_port(bad), None);
        }
    }

    // The executable is created in a private temporary directory. It has no
    // runtime client. It uses shell builtins and /bin/sleep to simulate
    // a stalled command without needing a real daemon.
    fn simulated<'a>(engine: &str, reporter: &'a dyn ModuleReporter) -> (Session, Runtime<'a>) {
        let (home, runtime) = simulated_unchecked(engine, reporter);
        runtime
            .session
            .checked_limits
            .set(ContainerLimits::V2 {
                memory_bytes: sandbox_memory_budget_bytes(),
                swap_bytes: 0,
                pids: TASK_LIMIT,
            })
            .unwrap();
        (home, runtime)
    }

    #[test]
    fn journal_precedes_launch_and_only_clean_sessions_retire_their_marker() {
        let dir = Session::create().unwrap();
        let session = Session::create().unwrap();
        let label = format!("{OWNER_KEY}={}", session.id);
        assert_eq!(recovery_label(&label), Some(label.as_str()));
        assert!(recovery_label(&format!("{label}/..")).is_none());
        session.journal(&dir.home).unwrap();
        assert!(dir.home.join(&label).exists());
        assert!(session.journal(&dir.home).is_err());
        drop(session);
        assert!(!dir.home.join(label).exists());
        let failed = Session::create().unwrap();
        failed.journal(&dir.home).unwrap();
        let marker = failed.marker.get().unwrap().clone();
        failed.cleanup_failure.set("unconfirmed".into()).unwrap();
        drop(failed);
        assert!(marker.exists());
    }

    fn simulated_unchecked<'a>(
        engine: &str,
        reporter: &'a dyn ModuleReporter,
    ) -> (Session, Runtime<'a>) {
        let dir = Session::create().unwrap();
        let path = dir.home.join(engine);
        // Concurrent forks can temporarily inherit a writable descriptor
        // to a freshly emitted executable (ETXTBSY). Share the read-only
        // fixture. Each simulation still has a private name, flags and log.
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/container-cli.sh");
        std::os::unix::fs::symlink(fixture, &path).unwrap();
        (
            dir,
            Runtime::connect(Interpreter { path }, reporter, Vec::new()).unwrap(),
        )
    }

    fn commands(runtime: &Runtime<'_>) -> String {
        std::fs::read_to_string(runtime.session.home.join("commands")).unwrap()
    }

    fn flag(runtime: &Runtime<'_>, name: &str) {
        std::fs::write(runtime.session.home.join(name), b"").unwrap();
    }

    #[derive(Default)]
    struct StopReporter {
        cancelled: AtomicBool,
        reasons: std::sync::Mutex<Vec<String>>,
        warnings: std::sync::Mutex<Vec<Warning>>,
    }

    impl ModuleReporter for StopReporter {
        fn sample(&self, _: &str, _: &str, _: u32, _: bool, _: f64, _: f64, _: f64) {}

        fn warn(&self, warning: Warning) {
            self.warnings.lock().unwrap().push(warning);
        }

        fn request_stop(&self, reason: &str) {
            self.reasons.lock().unwrap().push(reason.to_owned());
            self.cancelled.store(true, Ordering::Release);
        }

        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::Acquire)
        }
    }

    #[test]
    fn a_runtime_accepting_flags_without_proving_limits_can_only_run_the_probe() {
        for engine in ["docker", "podman"] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated_unchecked(engine, &reporter);
            assert!(matches!(
                runtime.probe_limits(&TEST_IMAGE),
                Err(ContainerError::UnverifiedLimits)
            ));
            assert!(matches!(
                Sandbox::launch(&runtime, &TEST_IMAGE, runtime.id(), &[]),
                Err(ContainerError::UnverifiedLimits)
            ));
            assert!(matches!(
                runtime.run_ephemeral(&TEST_IMAGE, runtime.id(), &["true"], CONTROL_TIMEOUT),
                Err(ContainerError::UnverifiedLimits)
            ));
            let log = commands(&runtime);
            assert_eq!(log.matches(" run ").count(), 1);
            assert!(log.contains("--entrypoint /bin/sleep"));
            assert!(log.contains(" rm -f -v "));
            assert!(!log.contains("--publish"));
            assert!(!runtime.is_cancelled());
        }
    }

    #[test]
    fn missing_images_never_trigger_an_implicit_or_explicit_pull() {
        let reporter = crate::module::NullReporter::default();
        for (engine, prefix) in [
            ("docker", "--host=unix:///var/run/docker.sock "),
            ("podman", "--remote=false "),
        ] {
            let (_dir, runtime) = simulated(engine, &reporter);
            runtime.ensure_image_present(&TEST_IMAGE).unwrap();
            flag(&runtime, "missing");
            assert!(runtime.ensure_image_present(&TEST_IMAGE).is_err());
            let log = commands(&runtime);
            assert!(log.lines().all(|line| line.starts_with(prefix)));
            assert!(log.contains(TEST_REFERENCE));
            assert!(!log.contains(" pull "));
            assert!(!log.contains(" run "));
        }
    }

    #[test]
    fn only_the_intended_service_receives_the_fixture_credentials() {
        let reporter = StopReporter::default();
        for engine in ["docker", "podman"] {
            let (_dir, runtime) = simulated(engine, &reporter);
            flag(&runtime, "echo-env");
            let redacted = "[redacted]";
            for (image, expected, variables) in [
                (
                    "mariadb",
                    "//[redacted]/[redacted]/",
                    &["MARIADB_PASSWORD", "MARIADB_ROOT_PASSWORD"][..],
                ),
                ("wordpress", "////[redacted]", &["WORDPRESS_DB_PASSWORD"]),
                (
                    "wordpress-cli",
                    "////[redacted]",
                    &["WORDPRESS_DB_PASSWORD"],
                ),
                (
                    "postgres",
                    "[redacted]/[redacted]///",
                    &["POSTGRES_PASSWORD", "PGPASSWORD"],
                ),
                ("valkey", "////", &[]),
                ("busybox", "////", &[]),
            ] {
                let image = Image::from_allow_list(image).unwrap();
                let output = runtime
                    .run_ephemeral_with(
                        image,
                        runtime.id(),
                        &["true"],
                        &Ephemeral::default(),
                        CONTROL_TIMEOUT,
                    )
                    .unwrap();
                assert!(output.succeeded());
                assert!(output.stdout.trim() == expected);
                assert!(output.stderr.trim() == if variables.is_empty() { "" } else { redacted });
                let log = commands(&runtime);
                let line = log.lines().last().unwrap();
                assert_eq!(line.matches("--env ").count(), variables.len());
                for key in variables {
                    assert!(line.contains(&format!("--env {key} ")));
                    assert!(!line.contains(&format!("{key}=")));
                }
                assert!(runtime
                    .control(&["info", "--format", runtime.version_template()])
                    .unwrap()
                    .succeeded());
            }
        }
    }

    #[test]
    fn launch_rejects_passwords_in_public_options_before_running_the_client() {
        let reporter = StopReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        let database = Image::from_allow_list("mariadb").unwrap();
        let env = ["MARIADB_ROOT_PASSWORD=sentinel".to_string()];
        let before = commands(&runtime);
        assert!(matches!(
            Sandbox::launch(&runtime, database, runtime.id(), &env),
            Err(ContainerError::PrivateEnvironment)
        ));
        assert!(matches!(
            runtime.run_ephemeral_with(
                database,
                runtime.id(),
                &["true"],
                &Ephemeral {
                    env: &env,
                    ..Ephemeral::default()
                },
                CONTROL_TIMEOUT
            ),
            Err(ContainerError::PrivateEnvironment)
        ));
        assert_eq!(before, commands(&runtime));
    }

    #[test]
    fn docker_loopback_publication_checks_the_engine_release() {
        for version in ["28.0.0", "v28.0.0+build.1", "28.0.1-0ubuntu1", "29.1.3"] {
            assert!(docker_loopback_supported(version), "{version}");
        }
        for version in [
            "",
            "27.9.9",
            "28",
            "28.0",
            "28.0.0-rc.1",
            "28.0.0.1",
            "29.0.x",
            "29.0.0\n20.0.0",
            "29.0.0-",
        ] {
            assert!(!docker_loopback_supported(version), "{version}");
        }
    }

    #[test]
    fn a_legacy_docker_daemon_can_only_launch_unpublished_work() {
        let reporter = StopReporter::default();
        let (_dir, mut runtime) = simulated("docker", &reporter);
        for version in ["27.5.1", "unknown"] {
            runtime.server_version = version.into();
            assert!(matches!(
                Sandbox::launch_without_waiting(
                    &runtime,
                    &TEST_IMAGE,
                    runtime.id(),
                    &Launch::default()
                ),
                Err(ContainerError::UnsafeLoopback)
            ));
        }
        assert!(!commands(&runtime).contains(" run "));
        let database = Image::from_allow_list("valkey").unwrap();
        let instance =
            Sandbox::launch_without_waiting(&runtime, database, runtime.id(), &Launch::default())
                .unwrap();
        drop(instance);
        let busybox = Image::from_allow_list("busybox").unwrap();
        runtime
            .run_ephemeral(busybox, runtime.id(), &["true"], CONTROL_TIMEOUT)
            .unwrap();
        let log = commands(&runtime);
        assert_eq!(log.matches(" run ").count(), 2);
        assert!(!log.contains("--publish"));
        let (_dir, mut podman) = simulated("podman", &reporter);
        podman.server_version = "5.2.2".into();
        assert!(podman.require_loopback().is_ok());
    }

    #[test]
    fn unexposed_databases_need_no_host_port() {
        for key in ["postgres", "valkey", "mariadb"] {
            let image = Image::from_allow_list(key).unwrap();
            let mut options = Launch::default();
            if key == "mariadb" {
                options.network = Some("darcbench-private");
            }
            let args = run_args(
                false,
                image,
                "owner",
                image.reference().unwrap(),
                "name",
                &options,
            );
            assert!(!args.iter().any(|a| a == "--publish"));
            assert!(args
                .windows(2)
                .any(|a| a[0] == "--network" && a[1] == options.network.unwrap_or("none")));
        }
    }

    #[test]
    fn only_an_empty_source_free_tmpfs_can_receive_podman_ownership_mapping() {
        for image in ALLOWED_IMAGES {
            let options = Launch::default();
            let args = run_args(
                true,
                image,
                "owner",
                image.reference().unwrap(),
                "name",
                &options,
            );
            let mounts: Vec<_> = args.windows(2).filter(|w| w[0] == "--mount").collect();
            assert_eq!(mounts.len(), usize::from(image.data_on_tmpfs));
            if image.data_on_tmpfs {
                assert_eq!(mounts[0][1], format!(
                    "type=tmpfs,destination={},tmpfs-size=536870912,tmpfs-mode=0700,notmpcopyup,U=true", image.data_dir
                ));
            }
            assert!(!args
                .iter()
                .any(|arg| matches!(arg.as_str(), "--tmpfs" | "--volume" | "-v")));
            assert_eq!(
                args.iter().filter(|s| s.contains("U=true")).count(),
                mounts.len()
            );
        }
    }

    #[test]
    fn a_foreground_failure_preserves_its_status_after_confirmed_auto_removal() {
        for engine in ["docker", "podman"] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated(engine, &reporter);
            flag(&runtime, "exit-one");
            flag(&runtime, "gone");
            let out = runtime
                .run_ephemeral_with(
                    &TEST_IMAGE,
                    runtime.id(),
                    &["false"],
                    &Ephemeral::default(),
                    CONTROL_TIMEOUT,
                )
                .unwrap();
            assert_eq!(out.status, Some(1));
            assert_eq!(out.stderr.trim(), "command failed");
            assert!(!runtime.is_cancelled());
            let log = commands(&runtime);
            assert!(log.contains(" ps --all --quiet --filter name=darcbench-"));
            assert!(!log.contains(" rm "));
            assert!(!log.contains("container inspect"));
        }
    }

    #[test]
    fn a_failed_or_ambiguous_auto_removal_check_cannot_excuse_unverified_cleanup() {
        for (flags, listed) in [
            (&["exit-one", "gone", "list-error"][..], true),
            (&["exit-one", "gone", "list-warning"], true),
            (&["exit-one", "foreign"], true),
            (&["failed", "gone"], false),
        ] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated("docker", &reporter);
            for file in flags {
                flag(&runtime, file);
            }
            let result =
                runtime.run_ephemeral(&TEST_IMAGE, runtime.id(), &["false"], CONTROL_TIMEOUT);
            assert!(
                matches!(result, Err(ContainerError::Cleanup(_))),
                "{flags:?}"
            );
            assert!(runtime.is_cancelled());
            let log = commands(&runtime);
            assert_eq!(log.contains(" ps "), listed);
            assert!(log.contains("container inspect"));
            assert!(!log.contains(" rm "));
        }
    }

    #[test]
    fn a_failed_start_cannot_remove_another_sessions_resources() {
        let reporter = crate::module::NullReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        let (_second_dir, second) = simulated("docker", &reporter);
        let tag = format!("darcbench-deploy:{}", runtime.id());
        runtime
            .build(&runtime.session.home, &tag, true, CONTROL_TIMEOUT)
            .unwrap();
        assert_ne!(runtime.id(), second.id());
        flag(&runtime, "failed");
        flag(&runtime, "foreign");
        assert!(Sandbox::launch(&runtime, &TEST_IMAGE, runtime.id(), &[]).is_err());
        assert!(matches!(
            runtime.run_ephemeral(&TEST_IMAGE, runtime.id(), &["true"], CONTROL_TIMEOUT),
            Err(ContainerError::Cleanup(_))
        ));
        runtime.remove_network(&format!("darcbench-{}", runtime.id()));
        assert!(!runtime.remove_image(&format!("darcbench-deploy:{}", runtime.id())));
        let log = commands(&runtime);
        assert!(log.contains("container inspect"));
        assert!(!log.contains(" rm "));
        assert!(!log.contains(" rmi "));
        assert!(!log.contains(" ps "));
        assert!(!log.contains(" ls "));
    }

    #[test]
    fn leaking_port_and_failed_start_remove_only_verified_ids() {
        let reporter = crate::module::NullReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        assert!(matches!(
            Sandbox::launch_without_waiting(
                &runtime,
                &TEST_IMAGE,
                runtime.id(),
                &Launch::default()
            ),
            Err(ContainerError::NoPort { .. })
        ));
        flag(&runtime, "failed");
        assert!(Sandbox::launch(&runtime, &TEST_IMAGE, runtime.id(), &[]).is_err());
        let log = commands(&runtime);
        let removed: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once(" rm -f -v "))
            .collect();
        assert_eq!(removed.len(), 2);
        assert!(removed.iter().all(|(_, id)| valid_id(id)));
    }

    #[test]
    fn cancelled_modules_stop_work_and_still_remove_owned_resources() {
        let reporter = crate::module::NullReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        let image = Image::from_allow_list("mariadb").unwrap();
        let network = runtime.create_network().unwrap();
        let tag = format!("darcbench-deploy:{}", runtime.id());
        runtime
            .build(&runtime.session.home, &tag, true, CONTROL_TIMEOUT)
            .unwrap();
        let sandbox = Sandbox::launch_without_waiting(
            &runtime,
            image,
            runtime.id(),
            &Launch {
                network: Some(&network),
                ..Launch::default()
            },
        )
        .unwrap();
        reporter.cancel();
        let before = commands(&runtime);
        let error = sandbox.exec(&["never-run"], CONTROL_TIMEOUT).unwrap_err();
        assert!(matches!(ModuleError::from(error), ModuleError::Cancelled));
        assert!(runtime.create_network().is_err());
        assert!(runtime
            .run_ephemeral(image, runtime.id(), &["true"], CONTROL_TIMEOUT)
            .is_err());
        assert_eq!(commands(&runtime), before);
        assert!(runtime.session.cleanup_failure.get().is_none());
        drop(sandbox);
        runtime.remove_network(&network);
        assert!(runtime.remove_image(&tag));
        let log = commands(&runtime);
        assert!(log.contains("build --pull=false"));
        assert!(log.contains("--network none"));
        assert!(log.contains(" rm -f -v "));
        assert!(log.contains(" network rm "));
        assert!(log.contains(" rmi darcbench-deploy:"));
        assert!(!log.contains("never-run"));
        assert!(!log.contains(" rmi -f "));
    }

    #[test]
    fn removal_failures_do_not_leave_a_clean_result() {
        let reporter = crate::module::NullReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        let image = Image::from_allow_list("valkey").unwrap();
        let sandbox =
            Sandbox::launch_without_waiting(&runtime, image, runtime.id(), &Launch::default())
                .unwrap();
        flag(&runtime, "remove-error");
        drop(sandbox);
        // NullReporter does not act on request_stop. The runtime itself must
        // still stop all clones from launching or reserving new resources.
        let before = commands(&runtime);
        let clone = runtime.clone();
        assert!(!clone.is_cancelled());
        assert!(matches!(
            Sandbox::launch_without_waiting(&clone, image, clone.id(), &Launch::default()),
            Err(ContainerError::Cleanup(_))
        ));
        assert!(matches!(
            clone.run_ephemeral(image, clone.id(), &["true"], CONTROL_TIMEOUT),
            Err(ContainerError::Cleanup(_))
        ));
        assert!(matches!(
            clone.create_network(),
            Err(ContainerError::Cleanup(_))
        ));
        let tag = format!("darcbench-deploy:{}", clone.id());
        assert!(matches!(
            clone.build(&clone.session.home, &tag, false, CONTROL_TIMEOUT),
            Err(ContainerError::Cleanup(_))
        ));
        assert!(!clone.session.image_pending.load(Ordering::Acquire));
        assert_eq!(commands(&clone), before);
        let output = ModuleOutput {
            metrics: vec![],
            warnings: vec![],
            context: Default::default(),
        };
        assert!(matches!(
            runtime.finish(Ok(output)),
            Err(ModuleError::Workload(_))
        ));
    }

    #[test]
    fn cleanup_failure_during_cancellation_stops_once_and_keeps_the_original_error() {
        let reporter = StopReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        let network = runtime.create_network().unwrap();
        let tag = format!("darcbench-deploy:{}", runtime.id());
        runtime
            .build(&runtime.session.home, &tag, true, CONTROL_TIMEOUT)
            .unwrap();
        let image = Image::from_allow_list("mariadb").unwrap();
        let sandbox =
            Sandbox::launch_without_waiting(&runtime, image, runtime.id(), &Launch::default())
                .unwrap();
        reporter.cancelled.store(true, Ordering::Release);
        flag(&runtime, "remove-error");
        drop(sandbox);
        assert!(!runtime.remove_image(&tag));
        runtime.remove_network(&network);
        let log = commands(&runtime);
        for command in [" rm -f -v ", " rmi ", " network rm "] {
            assert!(log.contains(command));
        }
        let error = runtime
            .finish(Err(ModuleError::Workload("initial failure".into())))
            .unwrap_err();
        let detail = error.to_string();
        let label = format!("{OWNER_KEY}={}", runtime.id());
        assert!(detail.contains("initial failure"));
        assert!(detail.contains("Container removal failed"));
        assert!(detail.contains(&label));
        let reasons = reporter.reasons.lock().unwrap();
        let warnings = reporter.warnings.lock().unwrap();
        assert_eq!(reasons.len(), 1);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, WarningCode::ValidationFailed);
        assert_eq!(warnings[0].message, reasons[0]);
        assert!(reasons[0].contains(&label));
        assert!(!reasons[0].contains('/'));
    }

    #[test]
    fn unverified_container_identity_prevents_removal_and_requests_a_stop() {
        for flag_name in ["inspect-error", "malformed", "foreign", "wrong-id"] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated("podman", &reporter);
            let image = Image::from_allow_list("valkey").unwrap();
            let sandbox =
                Sandbox::launch_without_waiting(&runtime, image, runtime.id(), &Launch::default())
                    .unwrap();
            flag(&runtime, flag_name);
            drop(sandbox);
            assert!(!commands(&runtime).contains(" rm "));
            assert!(reporter.is_cancelled());
            let error = runtime.finish(Err(ModuleError::Cancelled)).unwrap_err();
            assert!(matches!(error, ModuleError::Workload(_)));
            assert!(error.to_string().contains(runtime.id()));
        }
    }

    #[test]
    fn failed_launch_and_failed_inspection_reach_the_caller_before_finish() {
        for ephemeral in [false, true] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated("docker", &reporter);
            flag(&runtime, "failed");
            flag(&runtime, "inspect-error");
            let error = if ephemeral {
                runtime
                    .run_ephemeral(&TEST_IMAGE, runtime.id(), &["true"], CONTROL_TIMEOUT)
                    .unwrap_err()
            } else {
                Sandbox::launch_without_waiting(
                    &runtime,
                    &TEST_IMAGE,
                    runtime.id(),
                    &Launch::default(),
                )
                .err()
                .unwrap()
            };
            assert!(reporter.is_cancelled());
            let operation = if ephemeral {
                "foreground command"
            } else {
                "detached launch"
            };
            assert!(error
                .to_string()
                .contains(&format!("{operation} failed with exit code 125")));
            assert!(!error.to_string().contains("simulated launch failure"));
            assert!(error.to_string().contains(runtime.id()));
            assert!(!commands(&runtime).contains(" rm "));
        }
    }

    #[test]
    fn startup_only_reports_a_kill_confirmed_by_the_engine() {
        for engine in ["docker", "podman"] {
            for marker in ["none", "oom", "oom-bad", "oom-stderr", "oom-failed"] {
                let reporter = StopReporter::default();
                let (_dir, runtime) = simulated(engine, &reporter);
                let sandbox = Sandbox::start_detached(
                    &runtime,
                    "testsvc",
                    &["run".into(), "--pull=never".into()],
                    Some(&TEST_IMAGE),
                )
                .unwrap();
                flag(&runtime, "early-exit");
                flag(&runtime, "exit-137");
                flag(&runtime, marker);
                let error = sandbox.wait_ready().unwrap_err().to_string();
                assert!(error.contains("exited (137)"));
                assert_eq!(error.contains("out-of-memory kill"), marker == "oom");
                assert!(!error.contains("private-marker"));
                drop(sandbox);
                let issued = commands(&runtime);
                assert_eq!(issued.matches("{{.State.OOMKilled}}").count(), 1);
                assert!(!issued.contains(" logs "));
                assert!(issued.contains(" rm -f -v "));
            }
        }
    }

    #[test]
    fn readiness_shares_one_deadline_across_probes_inspection_and_sleep() {
        for mode in ["slow-probe", "slow-inspect", "poll", "expired", "success"] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated("docker", &reporter);
            let sandbox = Sandbox::start_detached(
                &runtime,
                "testsvc",
                &["run".into(), "--pull=never".into()],
                Some(&TEST_IMAGE),
            )
            .unwrap();
            if mode != "success" {
                flag(&runtime, "failed");
            }
            flag(&runtime, mode);
            let budget = match mode {
                "expired" => Duration::ZERO,
                "success" => READY_TIMEOUT,
                _ => Duration::from_millis(150),
            };
            let started = Instant::now();
            let result = sandbox.wait_ready_for(budget);
            let elapsed = started.elapsed();
            if mode == "success" {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(ContainerError::NotReady { waited, .. }) if waited == budget)
                );
                assert!(elapsed >= budget);
                // The fake commands sleep for ten seconds. Allow generous
                // scheduler slack without permitting a new five-second probe.
                assert!(elapsed < Duration::from_secs(4), "{mode} took {elapsed:?}");
            }
            drop(sandbox);
            let issued = commands(&runtime);
            assert_eq!(issued.contains(" exec "), mode != "expired");
            if matches!(mode, "expired" | "success" | "slow-probe") {
                assert!(!issued.contains("{{.State.Status}}"));
            }
            assert!(!issued.contains("{{.State.OOMKilled}}"));
            assert!(issued.contains(" rm -f -v "));
        }
    }

    #[test]
    fn readiness_propagates_cancellation_without_another_daemon_call() {
        for mode in ["slow-probe", "slow-inspect", "poll"] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated("docker", &reporter);
            let sandbox = Sandbox::start_detached(
                &runtime,
                "testsvc",
                &["run".into(), "--pull=never".into()],
                Some(&TEST_IMAGE),
            )
            .unwrap();
            flag(&runtime, "failed");
            flag(&runtime, mode);
            let path = runtime.session.home.join("commands");
            let stop = if mode == "slow-probe" {
                " exec "
            } else {
                "{{.State.Status}}"
            };
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let started = Instant::now();
                    while !std::fs::read_to_string(&path)
                        .unwrap_or_default()
                        .contains(stop)
                        && started.elapsed() < Duration::from_secs(3)
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    reporter.request_stop("readiness test");
                });
                sandbox.wait_ready_for(Duration::from_secs(5))
            });
            assert!(matches!(
                result.map_err(ModuleError::from),
                Err(ModuleError::Cancelled)
            ));
            drop(sandbox);
            let issued = commands(&runtime);
            assert!(issued.contains(stop));
            assert_eq!(issued.matches(" exec ").count(), 1);
            assert_eq!(
                issued.matches("{{.State.Status}}").count(),
                usize::from(mode != "slow-probe")
            );
            assert!(issued.contains(" rm -f -v "));
        }
    }

    #[test]
    fn service_exit_reports_a_verified_status_without_requesting_any_logs() {
        for engine in ["docker", "podman"] {
            let reporter = StopReporter::default();
            let (_dir, runtime) = simulated(engine, &reporter);
            let image = Image::from_allow_list("valkey").unwrap();
            let sandbox =
                Sandbox::launch_without_waiting(&runtime, image, runtime.id(), &Launch::default())
                    .unwrap();
            flag(&runtime, "early-exit");
            let error = sandbox.wait_ready().unwrap_err();
            assert!(matches!(&error, ContainerError::Exited { status, log, .. }
                if status == "exited (17)" && log.is_empty()));
            assert!(!error.to_string().contains("private-marker"));
            drop(sandbox);
            let issued = commands(&runtime);
            assert!(issued.contains(" inspect --format "));
            assert!(issued.contains(" rm -f -v "));
            assert!(!issued.contains(" logs "));
        }
    }

    #[test]
    fn private_network_and_identity_failures_do_not_publish_daemon_text() {
        let reporter = StopReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        assert_eq!(runtime.identity(), ("29.1.3".into(), "overlay2".into()));
        flag(&runtime, "bad-info");
        assert_eq!(runtime.identity(), ("unknown".into(), "unknown".into()));
        flag(&runtime, "bad-network");
        let error = runtime.create_network().unwrap_err().to_string();
        assert!(error.contains("network creation failed with exit code 23"));
        assert!(!error.contains("private-marker"));
        assert!(commands(&runtime).contains(" network rm "));
        for error in [
            ContainerError::NotReady {
                waited: READY_TIMEOUT,
                log: "private-marker".into(),
            },
            ContainerError::Exited {
                waited: READY_TIMEOUT,
                status: "dead (1)".into(),
                log: "private-marker".into(),
            },
        ] {
            assert!(!error.to_string().contains("private-marker"));
        }
    }

    #[test]
    fn failed_inspection_cannot_authorise_removing_an_image_or_a_network() {
        let reporter = StopReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        let network = runtime.create_network().unwrap();
        let tag = format!("darcbench-deploy:{}", runtime.id());
        flag(&runtime, "failed");
        assert!(!runtime
            .build(&runtime.session.home, &tag, true, CONTROL_TIMEOUT)
            .unwrap()
            .succeeded());
        flag(&runtime, "inspect-error");
        assert!(!runtime.remove_image(&tag));
        assert!(reporter.is_cancelled());
        runtime.remove_network(&network);
        let log = commands(&runtime);
        assert!(log.contains(" image inspect "));
        assert!(log.contains(" network inspect "));
        assert!(!log.contains(" rmi "));
        assert!(!log.contains(" network rm "));
        assert_eq!(reporter.reasons.lock().unwrap().len(), 1);
    }

    #[test]
    fn rejected_port_preserves_the_probe_error_and_any_cleanup_failure() {
        let reporter = StopReporter::default();
        let (_dir, runtime) = simulated("docker", &reporter);
        flag(&runtime, "remove-error");
        // The simulator returns conflicting bindings, so no connection is made.
        let Err(error) = Sandbox::launch_without_waiting(
            &runtime,
            &TEST_IMAGE,
            runtime.id(),
            &Launch::default(),
        ) else {
            panic!("conflicting port bindings were accepted");
        };
        assert!(reporter.is_cancelled());
        let detail = error.to_string();
        assert!(detail.contains("no loopback port"));
        assert!(detail.contains("Container removal failed"));
        assert!(detail.contains(runtime.id()));
    }

    #[test]
    fn documented_container_contracts_match_the_compiled_modules() {
        use crate::module::BenchmarkModule;
        let cases: [(&dyn BenchmarkModule, &str); 4] = [
            (
                &crate::database_oltp::DatabaseOltp::new(),
                include_str!("../../../benchmarks/database/database.oltp.json"),
            ),
            (
                &crate::database_cache::DatabaseCache::new(),
                include_str!("../../../benchmarks/database/database.cache.json"),
            ),
            (
                &crate::wordpress_site::WordpressSite::new(),
                include_str!("../../../benchmarks/wordpress/wordpress.site.json"),
            ),
            (
                &crate::deployment_container::DeploymentContainer::new(),
                include_str!("../../../benchmarks/deployment/deployment.container.json"),
            ),
        ];
        for (module, document) in cases {
            let manifest = serde_json::to_value(module.manifest()).unwrap();
            let supplied: serde_json::Value = serde_json::from_str(document).unwrap();
            for field in [
                "version",
                "dependencies",
                "max_bytes_written",
                "max_network_bytes",
                "cleanup",
                "limitations",
                "comparability",
            ] {
                assert_eq!(
                    manifest[field], supplied[field],
                    "{} {field}",
                    manifest["id"]
                );
            }
        }
    }

    #[test]
    fn no_failure_to_get_a_container_offers_a_host_fallback() {
        // The one thing this module must never do. Asserted on the text an
        // operator reads, because that is where a fallback would first be
        // offered.
        let error = ContainerError::NoRuntime {
            candidates: RUNTIMES.join(", "),
            rejections: String::new(),
        };
        let message = error.to_string();
        assert!(message.contains("not measured"));
        assert!(
            message.contains("will not use one already on this machine"),
            "{message}"
        );
    }
}
